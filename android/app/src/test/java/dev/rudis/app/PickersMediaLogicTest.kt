package dev.rudis.app

import android.app.NotificationManager
import android.media.AudioManager
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.ByteArrayInputStream
import java.io.File
import java.io.InputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

class PickersMediaLogicTest {

    @get:Rule
    val tempFolder = TemporaryFolder()

    // ---- 1. session_epoch filtering & clearUploadCache ----

    @Test
    fun sessionEpochAcceptsCurrentAndDiscardsStaleFile() {
        val uploadsDir = tempFolder.newFolder("uploads")
        val manager = UploadCacheManager(initialEpoch = 1L)
        val epoch1 = manager.currentEpoch()
        assertEquals(1L, epoch1)

        // Active epoch accepts the file and keeps it on disk.
        val validFile = File(uploadsDir, "valid.bin").apply { writeBytes(byteArrayOf(1, 2, 3)) }
        assertTrue(manager.acceptOrDiscardFile(epoch1, validFile))
        assertTrue(validFile.exists())

        // After bumpEpoch() (e.g. Logout / SessionRevoked), old epoch is rejected and file deleted.
        val epoch2 = manager.bumpEpoch()
        assertEquals(2L, epoch2)
        assertFalse(manager.acceptOrDiscardFile(epoch1, validFile))
        assertFalse(validFile.exists())

        // New epoch is accepted.
        val validFile2 = File(uploadsDir, "valid2.bin").apply { writeBytes(byteArrayOf(4, 5)) }
        assertTrue(manager.acceptOrDiscardFile(epoch2, validFile2))
        assertTrue(validFile2.exists())
    }

    @Test
    fun clearUploadCacheDeletesAllFilesAndBumpsEpoch() {
        val uploadsDir = tempFolder.newFolder("uploads_clear")
        val manager = UploadCacheManager(initialEpoch = 1L)
        val epoch1 = manager.currentEpoch()

        val f1 = File(uploadsDir, "a.jpg").apply { writeBytes(ByteArray(128)) }
        val f2 = File(uploadsDir, "b.pdf").apply { writeBytes(ByteArray(256)) }
        assertTrue(f1.exists() && f2.exists())

        val epoch2 = manager.clearUploadCache(uploadsDir)
        assertEquals(epoch1 + 1L, epoch2)
        assertFalse(f1.exists())
        assertFalse(f2.exists())
        assertTrue(!uploadsDir.exists() || (uploadsDir.listFiles()?.isEmpty() == true))

        // Late copy attempt using old epoch is rejected immediately without creating any file.
        val lateResult = manager.streamCopyWithLimit(
            uploadsDir = uploadsDir,
            capturedEpoch = epoch1,
            input = ByteArrayInputStream(byteArrayOf(9, 9, 9)),
            rawFilename = "late.jpg",
            maxBytes = 1024L,
        )
        assertEquals(StreamCopyResult.StaleEpoch, lateResult)
        assertTrue(!uploadsDir.exists() || (uploadsDir.listFiles()?.isEmpty() == true))
    }

    @Test
    fun midStreamEpochBumpAbortsAndDeletesPartialFile() {
        val uploadsDir = tempFolder.newFolder("uploads_midstream")
        val manager = UploadCacheManager(initialEpoch = 1L)
        val capturedEpoch = manager.currentEpoch()

        // Custom stream that yields one chunk, then bumps epoch (simulating Logout during upload).
        var chunks = 0
        val racingStream = object : InputStream() {
            override fun read(): Int = -1
            override fun read(b: ByteArray, off: Int, len: Int): Int {
                chunks++
                if (chunks == 1) {
                    val n = minOf(len, 1024)
                    for (i in 0 until n) b[off + i] = 0x2A
                    return n
                }
                if (chunks == 2) {
                    manager.bumpEpoch()
                    val n = minOf(len, 1024)
                    for (i in 0 until n) b[off + i] = 0x2B
                    return n
                }
                return -1
            }
        }

        val result = manager.streamCopyWithLimit(
            uploadsDir = uploadsDir,
            capturedEpoch = capturedEpoch,
            input = racingStream,
            rawFilename = "big.bin",
            maxBytes = 1024L * 1024L,
        )
        assertEquals(StreamCopyResult.StaleEpoch, result)
        assertEquals(0, uploadsDir.listFiles()?.size ?: 0)
    }

    // ---- 2. Streaming copy with max_attachment_bytes ----

    @Test
    fun streamCopyExactLimitSucceedsAndOverLimitDeletesTempFile() {
        val uploadsDir = tempFolder.newFolder("uploads_limit")
        val manager = UploadCacheManager(initialEpoch = 1L)
        val epoch = manager.currentEpoch()

        // 150 KiB > 64 KiB buffer to exercise multi-chunk streaming.
        val limit = 150 * 1024L
        val exactPayload = ByteArray(limit.toInt()) { (it % 251).toByte() }
        val okRes = manager.streamCopyWithLimit(
            uploadsDir = uploadsDir,
            capturedEpoch = epoch,
            input = ByteArrayInputStream(exactPayload),
            rawFilename = "exact.bin",
            maxBytes = limit,
        )
        assertTrue(okRes is StreamCopyResult.Success)
        val success = okRes as StreamCopyResult.Success
        assertEquals(limit, success.bytesWritten)
        assertTrue(success.file.exists())
        assertArrayEquals(exactPayload, success.file.readBytes())
        success.file.delete()

        // limit + 1 byte -> ExceedsLimit and partial file must be deleted.
        val overPayload = ByteArray((limit + 1L).toInt()) { 0x55 }
        val overRes = manager.streamCopyWithLimit(
            uploadsDir = uploadsDir,
            capturedEpoch = epoch,
            input = ByteArrayInputStream(overPayload),
            rawFilename = "over.bin",
            maxBytes = limit,
        )
        assertEquals(StreamCopyResult.ExceedsLimit(limit), overRes)
        assertEquals(0, uploadsDir.listFiles()?.size ?: 0)
    }

    // ---- 3. Filename sanitization (path traversal protection) ----

    @Test
    fun sanitizeFilenamePreventsPathTraversal() {
        assertEquals("evil.png", sanitizeFilename("../../evil.png"))
        assertEquals("secret.txt", sanitizeFilename("..\\..\\secret.txt"))
        assertEquals("photo.jpg", sanitizeFilename("dir/sub/photo.jpg"))
        assertEquals("file", sanitizeFilename(".."))
        assertEquals("file", sanitizeFilename("."))
        assertEquals("file", sanitizeFilename(""))
        assertEquals("file", sanitizeFilename(null))
        assertEquals("hidden.png", sanitizeFilename("...hidden.png"))
        assertEquals("a_b.png", sanitizeFilename("a..b.png"))
        assertEquals("clean.jpg", sanitizeFilename("cl\u0000ean\n.jpg"))
    }

    // ---- 4. WAV PCM clip generator for AndroidNotificationSink ----

    @Test
    fun wavSfxGeneratorProducesValidRiffWaveHeaderAndAudioData() {
        for (kind in SfxKind.entries) {
            val wav = WavSfxGenerator.generate(kind)
            assertTrue("${kind.name}: WAV must exceed 44-byte header", wav.size > WavSfxGenerator.HEADER_BYTES)

            // Validate RIFF / WAVE / fmt / data markers.
            assertEquals("RIFF", String(wav, 0, 4, Charsets.US_ASCII))
            assertEquals("WAVE", String(wav, 8, 4, Charsets.US_ASCII))
            assertEquals("fmt ", String(wav, 12, 4, Charsets.US_ASCII))
            assertEquals("data", String(wav, 36, 4, Charsets.US_ASCII))

            val bb = ByteBuffer.wrap(wav).order(ByteOrder.LITTLE_ENDIAN)
            val riffChunkSize = bb.getInt(4)
            val fmtChunkSize = bb.getInt(16)
            val audioFormat = bb.getShort(20).toInt()
            val channels = bb.getShort(22).toInt()
            val sampleRate = bb.getInt(24)
            val byteRate = bb.getInt(28)
            val blockAlign = bb.getShort(32).toInt()
            val bitsPerSample = bb.getShort(34).toInt()
            val dataSize = bb.getInt(40)

            assertEquals(wav.size - 8, riffChunkSize)
            assertEquals(16, fmtChunkSize)
            assertEquals(1, audioFormat) // PCM
            assertEquals(WavSfxGenerator.CHANNELS, channels)
            assertEquals(WavSfxGenerator.SAMPLE_RATE, sampleRate)
            assertEquals(WavSfxGenerator.SAMPLE_RATE * 2, byteRate)
            assertEquals(2, blockAlign)
            assertEquals(WavSfxGenerator.BITS_PER_SAMPLE, bitsPerSample)
            assertEquals(wav.size - WavSfxGenerator.HEADER_BYTES, dataSize)
            assertTrue("${kind.name}: dataSize must be > 0", dataSize > 0)
            assertEquals(0, dataSize % 2)

            // Verify PCM audio contains non-zero waveform samples.
            var nonZero = false
            for (i in WavSfxGenerator.HEADER_BYTES until wav.size step 2) {
                if (bb.getShort(i).toInt() != 0) {
                    nonZero = true
                    break
                }
            }
            assertTrue("${kind.name}: WAV audio must not be all silence", nonZero)
        }
    }

    // ---- 5. DND / silent gate & event serialization ----

    @Test
    fun notificationSoundRespectsSilentAndDndModes() {
        assertTrue(
            isNotificationSoundAllowed(
                AudioManager.RINGER_MODE_NORMAL,
                NotificationManager.INTERRUPTION_FILTER_ALL,
            ),
        )
        assertFalse(
            isNotificationSoundAllowed(
                AudioManager.RINGER_MODE_SILENT,
                NotificationManager.INTERRUPTION_FILTER_ALL,
            ),
        )
        assertFalse(
            isNotificationSoundAllowed(
                AudioManager.RINGER_MODE_VIBRATE,
                NotificationManager.INTERRUPTION_FILTER_ALL,
            ),
        )
        assertFalse(
            isNotificationSoundAllowed(
                AudioManager.RINGER_MODE_NORMAL,
                NotificationManager.INTERRUPTION_FILTER_NONE,
            ),
        )
        assertFalse(
            isNotificationSoundAllowed(
                AudioManager.RINGER_MODE_NORMAL,
                NotificationManager.INTERRUPTION_FILTER_PRIORITY,
            ),
        )
    }

    @Test
    fun serializePickedFileEventsMatchRustProtocolSchema() {
        val uploadJson = serializeUploadPickedFileEvent(
            sessionEpoch = 3L,
            chatId = "00000000-0000-0000-0000-000000000001",
            path = "/cache/uploads/u-photo.jpg",
            filename = "photo.jpg",
            mimeType = "image/jpeg",
            mode = "image",
        )
        assertEquals(
            "{\"type\":\"upload_picked_file\"," +
                "\"session_epoch\":3," +
                "\"chat_id\":\"00000000-0000-0000-0000-000000000001\"," +
                "\"path\":\"/cache/uploads/u-photo.jpg\"," +
                "\"filename\":\"photo.jpg\"," +
                "\"mime_type\":\"image/jpeg\"," +
                "\"mode\":\"image\"}",
            uploadJson,
        )

        val avatarJson = serializeAvatarPickedFileEvent(
            sessionEpoch = 4L,
            path = "/cache/uploads/u-ava.png",
            filename = "ava.png",
        )
        assertEquals(
            "{\"type\":\"avatar_picked_file\"," +
                "\"session_epoch\":4," +
                "\"path\":\"/cache/uploads/u-ava.png\"," +
                "\"filename\":\"ava.png\"}",
            avatarJson,
        )
    }
}
