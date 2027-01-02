package dev.rudis.app

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioManager
import android.media.Ringtone
import android.media.RingtoneManager
import android.media.SoundPool
import android.os.Build
import android.os.VibrationAttributes
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.util.Log
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import kotlin.math.PI
import kotlin.math.roundToInt
import kotlin.math.sin

internal enum class SfxKind(val fileName: String) {
    MESSAGE("sfx_message.wav"),
    MUTE("sfx_mute.wav"),
    UNMUTE("sfx_unmute.wav"),
    DEAFEN("sfx_deafen.wav"),
    UNDEAFEN("sfx_undeafen.wav"),
    CALL_JOIN("sfx_call_join.wav"),
    CALL_LEAVE("sfx_call_leave.wav"),
}

/**
 * Pure JVM-testable programmatic 16-bit mono PCM WAV generator for in-process UI sound effects.
 * Avoids shipping binary audio assets in `res/raw/`.
 */
internal object WavSfxGenerator {
    const val HEADER_BYTES = 44
    const val SAMPLE_RATE = 24_000
    const val CHANNELS = 1
    const val BITS_PER_SAMPLE = 16

    fun generate(kind: SfxKind): ByteArray = when (kind) {
        SfxKind.MESSAGE -> buildTwoToneWav(660.0, 55, 880.0, 65, amplitude = 0.28)
        SfxKind.MUTE -> buildSweepWav(520.0, 360.0, 75, amplitude = 0.24)
        SfxKind.UNMUTE -> buildSweepWav(360.0, 520.0, 75, amplitude = 0.24)
        SfxKind.DEAFEN -> buildSweepWav(440.0, 280.0, 90, amplitude = 0.26)
        SfxKind.UNDEAFEN -> buildSweepWav(280.0, 440.0, 90, amplitude = 0.26)
        SfxKind.CALL_JOIN -> buildTwoToneWav(523.25, 65, 659.25, 75, amplitude = 0.28)
        SfxKind.CALL_LEAVE -> buildTwoToneWav(523.25, 65, 392.0, 80, amplitude = 0.28)
    }

    private fun buildTwoToneWav(
        freq1Hz: Double,
        duration1Ms: Int,
        freq2Hz: Double,
        duration2Ms: Int,
        amplitude: Double,
    ): ByteArray {
        val n1 = (SAMPLE_RATE * duration1Ms) / 1000
        val n2 = (SAMPLE_RATE * duration2Ms) / 1000
        val samples = ShortArray(n1 + n2)
        fillSine(samples, 0, n1, freq1Hz, freq1Hz, amplitude)
        fillSine(samples, n1, n2, freq2Hz, freq2Hz, amplitude)
        return encodePcm16Wav(samples, SAMPLE_RATE)
    }

    private fun buildSweepWav(
        startHz: Double,
        endHz: Double,
        durationMs: Int,
        amplitude: Double,
    ): ByteArray {
        val count = (SAMPLE_RATE * durationMs) / 1000
        val samples = ShortArray(count)
        fillSine(samples, 0, count, startHz, endHz, amplitude)
        return encodePcm16Wav(samples, SAMPLE_RATE)
    }

    private fun fillSine(
        dest: ShortArray,
        offset: Int,
        count: Int,
        startHz: Double,
        endHz: Double,
        amplitude: Double,
    ) {
        if (count <= 0) return
        val fadeSamples = (SAMPLE_RATE * 6 / 1000).coerceAtMost(count / 3).coerceAtLeast(1)
        var phase = 0.0
        for (i in 0 until count) {
            val t = i.toDouble() / count.toDouble()
            val freq = startHz + (endHz - startHz) * t
            phase += 2.0 * PI * freq / SAMPLE_RATE.toDouble()
            val env = when {
                i < fadeSamples -> i.toDouble() / fadeSamples.toDouble()
                i >= count - fadeSamples -> (count - 1 - i).toDouble() / fadeSamples.toDouble()
                else -> 1.0
            }
            val sample = (sin(phase) * amplitude * env * Short.MAX_VALUE.toDouble())
                .roundToInt()
                .coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt())
            dest[offset + i] = sample.toShort()
        }
    }

    internal fun encodePcm16Wav(samples: ShortArray, sampleRate: Int): ByteArray {
        val dataSize = samples.size * 2
        val totalSize = HEADER_BYTES + dataSize
        val out = ByteArray(totalSize)

        // "RIFF"
        out[0] = 'R'.code.toByte()
        out[1] = 'I'.code.toByte()
        out[2] = 'F'.code.toByte()
        out[3] = 'F'.code.toByte()
        writeIntLe(out, 4, 36 + dataSize)
        // "WAVE"
        out[8] = 'W'.code.toByte()
        out[9] = 'A'.code.toByte()
        out[10] = 'V'.code.toByte()
        out[11] = 'E'.code.toByte()
        // "fmt "
        out[12] = 'f'.code.toByte()
        out[13] = 'm'.code.toByte()
        out[14] = 't'.code.toByte()
        out[15] = ' '.code.toByte()
        writeIntLe(out, 16, 16) // PCM fmt chunk size
        writeShortLe(out, 20, 1) // AudioFormat = PCM
        writeShortLe(out, 22, CHANNELS)
        writeIntLe(out, 24, sampleRate)
        writeIntLe(out, 28, sampleRate * CHANNELS * (BITS_PER_SAMPLE / 8)) // ByteRate
        writeShortLe(out, 32, CHANNELS * (BITS_PER_SAMPLE / 8)) // BlockAlign
        writeShortLe(out, 34, BITS_PER_SAMPLE)
        // "data"
        out[36] = 'd'.code.toByte()
        out[37] = 'a'.code.toByte()
        out[38] = 't'.code.toByte()
        out[39] = 'a'.code.toByte()
        writeIntLe(out, 40, dataSize)

        var pos = HEADER_BYTES
        for (sample in samples) {
            val v = sample.toInt()
            out[pos] = (v and 0xFF).toByte()
            out[pos + 1] = ((v ushr 8) and 0xFF).toByte()
            pos += 2
        }
        return out
    }

    private fun writeIntLe(buf: ByteArray, offset: Int, value: Int) {
        buf[offset] = (value and 0xFF).toByte()
        buf[offset + 1] = ((value ushr 8) and 0xFF).toByte()
        buf[offset + 2] = ((value ushr 16) and 0xFF).toByte()
        buf[offset + 3] = ((value ushr 24) and 0xFF).toByte()
    }

    private fun writeShortLe(buf: ByteArray, offset: Int, value: Int) {
        buf[offset] = (value and 0xFF).toByte()
        buf[offset + 1] = ((value ushr 8) and 0xFF).toByte()
    }
}

/**
 * Pure JVM-testable DND/silent-mode gate.
 * Plays sound only when the device is in normal ringer mode and not in Do Not Disturb.
 */
internal fun isNotificationSoundAllowed(ringerMode: Int, interruptionFilter: Int): Boolean {
    if (ringerMode != AudioManager.RINGER_MODE_NORMAL) {
        return false
    }
    return interruptionFilter == NotificationManager.INTERRUPTION_FILTER_ALL ||
        interruptionFilter == NotificationManager.INTERRUPTION_FILTER_UNKNOWN
}

/**
 * Pure JVM-testable vibration gate for incoming call ringtone.
 * Vibrates in `RINGER_MODE_VIBRATE` and `RINGER_MODE_NORMAL` when not in Do Not Disturb.
 */
internal fun isRingtoneVibrationAllowed(ringerMode: Int, interruptionFilter: Int): Boolean {
    val dndAllows = interruptionFilter == NotificationManager.INTERRUPTION_FILTER_ALL ||
        interruptionFilter == NotificationManager.INTERRUPTION_FILTER_UNKNOWN
    if (!dndAllows) {
        return false
    }
    return ringerMode == AudioManager.RINGER_MODE_VIBRATE ||
        ringerMode == AudioManager.RINGER_MODE_NORMAL
}

/**
 * In-process Android notification, sound effects (`SoundPool` with generated PCM/WAV clips
 * cached in `cacheDir/sfx/`), and incoming call ringtone sink.
 *
 * Ringtone uses `USAGE_NOTIFICATION_RINGTONE` without requesting `AudioFocus` so it never
 * conflicts with `LiveKitBridge` call `AudioFocus`.
 */
class AndroidNotificationSink : NotificationDelegate {

    companion object {
        private const val TAG = "RudisNotificationSink"
        private const val SFX_DIR = "sfx"
        private const val CHANNEL_MESSAGES = "rudis_messages"
        private const val CHANNEL_MESSAGES_NAME = "Сообщения"
        private const val SFX_VOLUME = 0.85f

        internal const val MSG_TAG = "msg"
        private const val MSG_REQUEST_CODE_BASE = 0x20000
        private const val MSG_REQUEST_CODE_MASK = 0x0FFFF
        private val RINGTONE_VIBRATION_PATTERN = longArrayOf(0L, 600L, 1000L)

        internal fun messageRequestCode(chatId: String): Int =
            MSG_REQUEST_CODE_BASE or (chatId.hashCode() and MSG_REQUEST_CODE_MASK)
    }

    private val sfxLock = Any()
    private val ringtoneLock = Any()
    private val sfxWorker: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "rudis-sfx-worker").apply { isDaemon = true }
    }

    private var soundPool: SoundPool? = null
    private val soundIds = ConcurrentHashMap<SfxKind, Int>()
    private val loadedSoundIds = ConcurrentHashMap.newKeySet<Int>()
    private val pendingPlayIds = ConcurrentHashMap.newKeySet<Int>()

    private var activeRingtone: Ringtone? = null
    private var activeVibrator: Vibrator? = null
    private var messageChannelCreated = false

    override fun notifyMessage(context: Context, chatId: String, title: String, body: String) {
        val appContext = context.applicationContext
        if (Build.VERSION.SDK_INT >= 33 &&
            appContext.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        val nm = appContext.getSystemService(NotificationManager::class.java) ?: return
        ensureMessageChannel(nm)

        val launchIntent = Intent(appContext, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            putExtra(MainActivity.EXTRA_CHAT_ID, chatId)
        }
        val pendingIntent = PendingIntent.getActivity(
            appContext,
            messageRequestCode(chatId),
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = Notification.Builder(appContext, CHANNEL_MESSAGES)
            .setSmallIcon(R.drawable.ic_call_notification)
            .setContentTitle(title)
            .setContentText(body)
            .setAutoCancel(true)
            .setContentIntent(pendingIntent)
            .build()
        try {
            nm.notify(MSG_TAG, chatId.hashCode(), notification)
        } catch (e: SecurityException) {
            Log.w(TAG, "notifyMessage SecurityException: $e")
        }
    }

    override fun startRingtone(context: Context, callId: String, callerName: String) {
        val appContext = context.applicationContext
        synchronized(ringtoneLock) {
            stopRingtoneLocked()
            val audioManager = appContext.getSystemService(AudioManager::class.java)
            val ringerMode = audioManager?.ringerMode ?: AudioManager.RINGER_MODE_NORMAL
            val notificationManager = appContext.getSystemService(NotificationManager::class.java)
            val interruptionFilter = notificationManager?.currentInterruptionFilter
                ?: NotificationManager.INTERRUPTION_FILTER_ALL

            if (isRingtoneVibrationAllowed(ringerMode, interruptionFilter)) {
                startRingtoneVibrationLocked(appContext)
            }

            if (!isNotificationSoundAllowed(ringerMode, interruptionFilter)) {
                return
            }
            val uri = RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE)
                ?: RingtoneManager.getDefaultUri(RingtoneManager.TYPE_NOTIFICATION)
                ?: return
            try {
                val ringtone = RingtoneManager.getRingtone(appContext, uri) ?: return
                ringtone.audioAttributes = AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                    .build()
                ringtone.isLooping = true
                ringtone.play()
                activeRingtone = ringtone
            } catch (e: Exception) {
                Log.w(TAG, "startRingtone failed: $e")
            }
        }
    }

    override fun stopRingtone(context: Context) {
        synchronized(ringtoneLock) {
            stopRingtoneLocked()
        }
    }

    override fun playMessageSound(context: Context) = playSfx(context, SfxKind.MESSAGE)

    override fun setUnreadBadge(context: Context, count: Int) {
        if (count == 0) {
            val nm = context.applicationContext.getSystemService(NotificationManager::class.java)
                ?: return
            try {
                for (active in nm.activeNotifications.orEmpty()) {
                    if (active.tag == MSG_TAG) {
                        nm.cancel(MSG_TAG, active.id)
                    }
                }
            } catch (e: RuntimeException) {
                Log.w(TAG, "setUnreadBadge cancel failed: $e")
            }
        }
    }

    override fun playMuteSound(context: Context) = playSfx(context, SfxKind.MUTE)

    override fun playUnmuteSound(context: Context) = playSfx(context, SfxKind.UNMUTE)

    override fun playDeafenSound(context: Context) = playSfx(context, SfxKind.DEAFEN)

    override fun playUndeafenSound(context: Context) = playSfx(context, SfxKind.UNDEAFEN)

    override fun playCallJoinSound(context: Context) = playSfx(context, SfxKind.CALL_JOIN)

    override fun playCallLeaveSound(context: Context) = playSfx(context, SfxKind.CALL_LEAVE)

    private fun stopRingtoneLocked() {
        val current = activeRingtone
        activeRingtone = null
        if (current != null) {
            try {
                if (current.isPlaying) {
                    current.stop()
                }
            } catch (e: Exception) {
                Log.w(TAG, "stopRingtone failed: $e")
            }
        }
        val vibrator = activeVibrator
        activeVibrator = null
        if (vibrator != null) {
            try {
                vibrator.cancel()
            } catch (e: Exception) {
                Log.w(TAG, "stopRingtone vibration cancel failed: $e")
            }
        }
    }

    private fun startRingtoneVibrationLocked(appContext: Context) {
        val vibrator = if (Build.VERSION.SDK_INT >= 31) {
            appContext.getSystemService(VibratorManager::class.java)?.defaultVibrator
        } else {
            @Suppress("DEPRECATION")
            appContext.getSystemService(Vibrator::class.java)
        } ?: return
        if (!vibrator.hasVibrator()) return
        try {
            val effect = VibrationEffect.createWaveform(RINGTONE_VIBRATION_PATTERN, 0)
            if (Build.VERSION.SDK_INT >= 33) {
                val attrs = VibrationAttributes.Builder()
                    .setUsage(VibrationAttributes.USAGE_RINGTONE)
                    .build()
                vibrator.vibrate(effect, attrs)
            } else {
                val audioAttrs = AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                    .build()
                @Suppress("DEPRECATION")
                vibrator.vibrate(effect, audioAttrs)
            }
            activeVibrator = vibrator
        } catch (e: Exception) {
            Log.w(TAG, "startRingtone vibration failed: $e")
        }
    }

    private fun isSoundAllowed(appContext: Context): Boolean {
        val audioManager = appContext.getSystemService(AudioManager::class.java)
        val ringerMode = audioManager?.ringerMode ?: AudioManager.RINGER_MODE_NORMAL
        val notificationManager = appContext.getSystemService(NotificationManager::class.java)
        val interruptionFilter = notificationManager?.currentInterruptionFilter
            ?: NotificationManager.INTERRUPTION_FILTER_ALL
        return isNotificationSoundAllowed(ringerMode, interruptionFilter)
    }

    private fun ensureMessageChannel(nm: NotificationManager) {
        if (messageChannelCreated) return
        val channel = NotificationChannel(
            CHANNEL_MESSAGES,
            CHANNEL_MESSAGES_NAME,
            NotificationManager.IMPORTANCE_DEFAULT,
        ).apply {
            setSound(null, null)
            enableVibration(false)
        }
        nm.createNotificationChannel(channel)
        messageChannelCreated = true
    }

    private fun playSfx(context: Context, kind: SfxKind) {
        val appContext = context.applicationContext
        if (!isSoundAllowed(appContext)) {
            return
        }
        val pool = getOrCreateSoundPool()
        val existingId = soundIds[kind]
        if (existingId != null) {
            if (existingId in loadedSoundIds) {
                pool.play(existingId, SFX_VOLUME, SFX_VOLUME, 1, 0, 1.0f)
            } else {
                pendingPlayIds.add(existingId)
            }
            return
        }

        sfxWorker.execute {
            try {
                val wavFile = ensureWavFile(appContext, kind)
                val loadedId = synchronized(sfxLock) {
                    soundIds[kind] ?: run {
                        val id = pool.load(wavFile.absolutePath, 1)
                        if (id != 0) {
                            soundIds[kind] = id
                            pendingPlayIds.add(id)
                        }
                        id
                    }
                }
                if (loadedId != 0 && loadedId in loadedSoundIds) {
                    pendingPlayIds.remove(loadedId)
                    pool.play(loadedId, SFX_VOLUME, SFX_VOLUME, 1, 0, 1.0f)
                }
            } catch (e: Exception) {
                Log.w(TAG, "Failed to load/play SFX ${kind.name}: $e")
            }
        }
    }

    private fun getOrCreateSoundPool(): SoundPool = synchronized(sfxLock) {
        soundPool ?: run {
            val attrs = AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_ASSISTANCE_SONIFICATION)
                .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                .build()
            SoundPool.Builder()
                .setMaxStreams(4)
                .setAudioAttributes(attrs)
                .build()
                .also { pool ->
                    pool.setOnLoadCompleteListener { sp, sampleId, status ->
                        if (status == 0) {
                            loadedSoundIds.add(sampleId)
                            if (pendingPlayIds.remove(sampleId)) {
                                sp.play(sampleId, SFX_VOLUME, SFX_VOLUME, 1, 0, 1.0f)
                            }
                        } else {
                            pendingPlayIds.remove(sampleId)
                        }
                    }
                    soundPool = pool
                }
        }
    }

    private fun ensureWavFile(appContext: Context, kind: SfxKind): File {
        val dir = File(appContext.cacheDir, SFX_DIR)
        if (!dir.exists()) {
            dir.mkdirs()
        }
        val file = File(dir, kind.fileName)
        if (file.isFile && file.length() > WavSfxGenerator.HEADER_BYTES) {
            return file
        }
        val bytes = WavSfxGenerator.generate(kind)
        FileOutputStream(file).use { out ->
            out.write(bytes)
            out.flush()
        }
        return file
    }
}
