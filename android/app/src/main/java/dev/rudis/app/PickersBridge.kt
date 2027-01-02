package dev.rudis.app

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import android.widget.Toast
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.util.Locale
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.roundToInt

internal sealed class StreamCopyResult {
    data class Success(val file: File, val bytesWritten: Long) : StreamCopyResult()
    data class ExceedsLimit(val limitBytes: Long) : StreamCopyResult()
    data object StaleEpoch : StreamCopyResult()
    data class IoError(val message: String) : StreamCopyResult()
}

/**
 * Pure JVM-testable upload cache and session-epoch manager for `PickersBridge`.
 *
 * Guarantees:
 * - Streaming copy with a fixed 64 KiB buffer (never loads files into RAM).
 * - Immediate abort and temp-file deletion when `maxBytes > 0` is exceeded.
 * - `sessionEpoch` starts at `1L` (matching Rust `RudisCoreHost::new`) and increments on
 *   every `clearUploadCache()` / `bumpEpoch()`, discarding late picker results.
 */
internal class UploadCacheManager(initialEpoch: Long = 1L) {

    companion object {
        const val COPY_BUFFER_BYTES = 64 * 1024
        private const val MAX_FILENAME_CHARS = 180
    }

    private val sessionEpoch = AtomicLong(initialEpoch)

    fun currentEpoch(): Long = sessionEpoch.get()

    fun bumpEpoch(): Long = sessionEpoch.incrementAndGet()

    fun isEpochValid(capturedEpoch: Long): Boolean = capturedEpoch == sessionEpoch.get()

    /**
     * Increments `sessionEpoch` first so any in-flight or late picker callback sees a stale
     * epoch, then deletes all files and subdirectories inside [uploadsDir].
     */
    fun clearUploadCache(uploadsDir: File): Long {
        val nextEpoch = sessionEpoch.incrementAndGet()
        if (uploadsDir.exists()) {
            uploadsDir.listFiles()?.forEach { child ->
                child.deleteRecursively()
            }
            uploadsDir.deleteRecursively()
        }
        return nextEpoch
    }

    /**
     * Checks whether [capturedEpoch] is still current. If stale, deletes [file] and returns
     * `false` so the caller never dispatches `upload_picked_file` / `avatar_picked_file`.
     */
    fun acceptOrDiscardFile(capturedEpoch: Long, file: File): Boolean {
        if (!isEpochValid(capturedEpoch)) {
            if (file.exists()) {
                file.delete()
            }
            return false
        }
        return true
    }

    /**
     * Streams [input] into a new file inside [uploadsDir] using a fixed buffer.
     * Enforces [maxBytes] on the fly when `maxBytes > 0`. Deletes the partial file on limit
     * overflow, stale epoch, or I/O failure.
     */
    fun streamCopyWithLimit(
        uploadsDir: File,
        capturedEpoch: Long,
        input: InputStream,
        rawFilename: String?,
        maxBytes: Long,
    ): StreamCopyResult {
        if (!isEpochValid(capturedEpoch)) {
            return StreamCopyResult.StaleEpoch
        }
        if (!uploadsDir.exists() && !uploadsDir.mkdirs() && !uploadsDir.isDirectory) {
            return StreamCopyResult.IoError("cannot create uploads directory")
        }

        val safeName = sanitizeFilename(rawFilename)
        val uniqueName = "upload-${UUID.randomUUID()}-$safeName"
        val target = File(uploadsDir, uniqueName)
        var totalWritten = 0L

        try {
            FileOutputStream(target).use { out ->
                val buffer = ByteArray(COPY_BUFFER_BYTES)
                while (true) {
                    if (!isEpochValid(capturedEpoch)) {
                        target.delete()
                        return StreamCopyResult.StaleEpoch
                    }
                    val read = input.read(buffer)
                    if (read == -1) break
                    if (maxBytes > 0L && read.toLong() > maxBytes - totalWritten) {
                        target.delete()
                        return StreamCopyResult.ExceedsLimit(maxBytes)
                    }
                    out.write(buffer, 0, read)
                    totalWritten += read.toLong()
                }
                out.flush()
            }
        } catch (e: IOException) {
            target.delete()
            return StreamCopyResult.IoError(e.message ?: "I/O error")
        } catch (e: SecurityException) {
            target.delete()
            return StreamCopyResult.IoError(e.message ?: "security error")
        }

        if (!acceptOrDiscardFile(capturedEpoch, target)) {
            return StreamCopyResult.StaleEpoch
        }
        return StreamCopyResult.Success(target, totalWritten)
    }
}

/**
 * Pure JVM-testable filename sanitizer preventing path traversal (`..`, `/`, `\`, control chars).
 */
internal fun sanitizeFilename(rawName: String?, fallback: String = "file"): String {
    if (rawName.isNullOrBlank()) return fallback
    val normalized = rawName.replace('\\', '/')
    val base = normalized.substringAfterLast('/')
    val cleaned = StringBuilder(base.length)
    for (ch in base) {
        if (ch.code < 0x20 || ch.code == 0x7F || ch == '/' || ch == '\\') {
            continue
        }
        cleaned.append(ch)
    }
    var candidate = cleaned.toString().trim()
    while (candidate.startsWith(".")) {
        candidate = candidate.removePrefix(".").trimStart()
    }
    while (candidate.contains("..")) {
        candidate = candidate.replace("..", "_")
    }
    if (candidate.isEmpty() || candidate == "." || candidate == "..") {
        return fallback
    }
    if (candidate.length > 180) {
        val dotIdx = candidate.lastIndexOf('.')
        candidate = if (dotIdx in 1 until candidate.length - 1 && candidate.length - dotIdx <= 16) {
            val ext = candidate.substring(dotIdx)
            candidate.substring(0, 180 - ext.length) + ext
        } else {
            candidate.substring(0, 180)
        }
    }
    return candidate
}

private fun escapePickerJsonString(value: String): String {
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
 * Pure JVM-testable serializer for `ActivityEvent::UploadPickedFile`
 * (`crates/rudis-android/src/protocol.rs`).
 */
internal fun serializeUploadPickedFileEvent(
    sessionEpoch: Long,
    chatId: String,
    path: String,
    filename: String,
    mimeType: String,
    mode: String,
): String =
    "{\"type\":\"upload_picked_file\"," +
        "\"session_epoch\":$sessionEpoch," +
        "\"chat_id\":${escapePickerJsonString(chatId)}," +
        "\"path\":${escapePickerJsonString(path)}," +
        "\"filename\":${escapePickerJsonString(filename)}," +
        "\"mime_type\":${escapePickerJsonString(mimeType)}," +
        "\"mode\":${escapePickerJsonString(mode)}}"

/**
 * Pure JVM-testable serializer for `ActivityEvent::AvatarPickedFile`
 * (`crates/rudis-android/src/protocol.rs`).
 */
internal fun serializeAvatarPickedFileEvent(
    sessionEpoch: Long,
    path: String,
    filename: String,
): String =
    "{\"type\":\"avatar_picked_file\"," +
        "\"session_epoch\":$sessionEpoch," +
        "\"path\":${escapePickerJsonString(path)}," +
        "\"filename\":${escapePickerJsonString(filename)}}"

internal fun formatAttachmentLimitRu(limitBytes: Long): String {
    val mb = 1024L * 1024L
    return if (limitBytes >= mb) {
        "${limitBytes / mb} МБ"
    } else {
        "${(limitBytes / 1024L).coerceAtLeast(1L)} КБ"
    }
}

internal enum class PickKind {
    PHOTO,
    FILE,
    AVATAR,
}

internal data class PendingPick(
    val kind: PickKind,
    val epoch: Long,
    val chatId: String,
    val maxAttachmentBytes: Long,
)

/**
 * Pure JVM-testable tracker ensuring a double-tap on picker buttons cannot overwrite
 * an active [PendingPick] while a system picker activity is already open.
 */
internal class PendingPickTracker {
    private val lock = Any()

    @Volatile
    private var pending: PendingPick? = null

    fun current(): PendingPick? = pending

    fun tryStart(pick: PendingPick): Boolean = synchronized(lock) {
        if (pending != null) {
            return false
        }
        pending = pick
        true
    }

    fun restoreIfEmpty(pick: PendingPick): Boolean = synchronized(lock) {
        if (pending != null) {
            return false
        }
        pending = pick
        true
    }

    fun consume(): PendingPick? = synchronized(lock) {
        val current = pending
        pending = null
        current
    }

    fun cancel(expected: PendingPick? = null) = synchronized(lock) {
        if (expected == null || pending == expected) {
            pending = null
        }
    }

    fun clear() = synchronized(lock) {
        pending = null
    }
}

/**
 * Pure JVM-testable Application-scope delivery queue for completed picked files.
 *
 * If `MainActivity` is destroyed/recreating while background copy/compression finishes,
 * the ready file and serialized event are retained until the next Activity attaches,
 * while still enforcing `UploadCacheManager` session-epoch invalidation.
 */
internal class PickedEventDeliveryQueue(
    private val cacheManager: UploadCacheManager,
) {
    private data class QueuedPickedEvent(
        val epoch: Long,
        val file: File,
        val payloadUtf8: ByteArray,
    )

    private val lock = Any()
    private val pending = ArrayDeque<QueuedPickedEvent>()

    fun enqueueOrDispatch(
        epoch: Long,
        file: File,
        payloadUtf8: ByteArray,
        dispatch: (ByteArray) -> Boolean,
    ): Boolean {
        if (!cacheManager.acceptOrDiscardFile(epoch, file)) {
            return false
        }
        if (dispatch(payloadUtf8)) {
            return true
        }
        synchronized(lock) {
            if (!cacheManager.acceptOrDiscardFile(epoch, file)) {
                return false
            }
            pending.addLast(QueuedPickedEvent(epoch = epoch, file = file, payloadUtf8 = payloadUtf8))
        }
        return false
    }

    fun flush(dispatch: (ByteArray) -> Boolean): Int {
        val snapshot = synchronized(lock) {
            if (pending.isEmpty()) return 0
            val copy = ArrayList(pending)
            pending.clear()
            copy
        }
        var delivered = 0
        for (index in snapshot.indices) {
            val item = snapshot[index]
            if (!cacheManager.acceptOrDiscardFile(item.epoch, item.file)) {
                continue
            }
            if (dispatch(item.payloadUtf8)) {
                delivered++
            } else {
                synchronized(lock) {
                    for (restIndex in snapshot.lastIndex downTo index) {
                        val rest = snapshot[restIndex]
                        if (cacheManager.acceptOrDiscardFile(rest.epoch, rest.file)) {
                            pending.addFirst(rest)
                        }
                    }
                }
                break
            }
        }
        return delivered
    }

    fun clearAndDeleteFiles() {
        val toDelete = synchronized(lock) {
            val copy = ArrayList(pending)
            pending.clear()
            copy
        }
        for (item in toDelete) {
            item.file.delete()
        }
    }

    fun pendingCount(): Int = synchronized(lock) { pending.size }
}

/**
 * Android system photo/file/avatar picker and upload-cache lifecycle bridge.
 *
 * Implements both [PickersDelegate] (called from `MainActivity`) and [HostShellDelegate]
 * (`HostShellBridge.clearUploadCache` called from Rust on any `auth_phase -> LoggedOut`).
 */
class PickersBridge : PickersDelegate, HostShellDelegate {

    companion object {
        private const val TAG = "RudisPickersBridge"
        const val UPLOADS_DIR = "uploads"
        const val DEFAULT_MAX_ATTACHMENT_BYTES = 100L * 1024L * 1024L
        const val DEFAULT_MAX_AVATAR_BYTES = 16L * 1024L * 1024L
        const val MAX_PICK_PHOTOS = 10

        const val REQUEST_PICK_PHOTOS = 0x4201
        const val REQUEST_PICK_FILES = 0x4202
        const val REQUEST_PICK_AVATAR = 0x4203

        private const val COMPRESS_MIN_BYTES = 120L * 1024L
        private const val COMPRESS_MAX_PX = 1600
        private const val COMPRESS_WEBP_QUALITY = 82

        private const val STATE_PICK_KIND = "rudis.pick.kind"
        private const val STATE_PICK_EPOCH = "rudis.pick.epoch"
        private const val STATE_PICK_CHAT_ID = "rudis.pick.chat_id"
        private const val STATE_PICK_MAX_BYTES = "rudis.pick.max_bytes"

        private const val MSG_NO_PICKER_APP = "На устройстве не найдено приложение для выбора файла"
        private const val MSG_READ_FAILED = "Не удалось открыть выбранный файл"

        internal fun isCompressibleRaster(mime: String?, name: String?): Boolean {
            if (mime != null) {
                val norm = mime.trim().lowercase(Locale.ROOT)
                if (norm.isNotEmpty()) {
                    return norm.startsWith("image/") &&
                        norm != "image/gif" &&
                        norm != "image/svg+xml"
                }
            }
            if (name == null) return false
            val lower = name.lowercase(Locale.ROOT)
            return lower.endsWith(".jpg") || lower.endsWith(".jpeg") || lower.endsWith(".png") ||
                lower.endsWith(".webp") || lower.endsWith(".heic") || lower.endsWith(".heif") ||
                lower.endsWith(".bmp")
        }

        internal fun replaceFileExtension(name: String, newExt: String): String {
            if (name.isEmpty()) return "image$newExt"
            val dot = name.lastIndexOf('.')
            val slash = maxOf(name.lastIndexOf('/'), name.lastIndexOf('\\'))
            return if (dot > slash + 1) {
                name.substring(0, dot) + newExt
            } else {
                name + newExt
            }
        }
    }

    private class AnimatedImageException : RuntimeException()

    private val cacheManager = UploadCacheManager(initialEpoch = 1L)
    private val pendingPickTracker = PendingPickTracker()
    private val pickedEventQueue = PickedEventDeliveryQueue(cacheManager)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val worker: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "rudis-picker-worker").apply { isDaemon = true }
    }

    override fun saveInstanceState(outState: Bundle) {
        val pending = pendingPickTracker.current() ?: return
        outState.putString(STATE_PICK_KIND, pending.kind.name)
        outState.putLong(STATE_PICK_EPOCH, pending.epoch)
        outState.putString(STATE_PICK_CHAT_ID, pending.chatId)
        outState.putLong(STATE_PICK_MAX_BYTES, pending.maxAttachmentBytes)
    }

    override fun restoreInstanceState(savedInstanceState: Bundle?) {
        if (savedInstanceState == null || pendingPickTracker.current() != null) return
        val kindName = savedInstanceState.getString(STATE_PICK_KIND) ?: return
        val kind = try {
            PickKind.valueOf(kindName)
        } catch (_: IllegalArgumentException) {
            return
        }
        val epoch = savedInstanceState.getLong(STATE_PICK_EPOCH, -1L)
        if (epoch <= 0L || !cacheManager.isEpochValid(epoch)) return
        val chatId = savedInstanceState.getString(STATE_PICK_CHAT_ID) ?: ""
        val defaultMax = if (kind == PickKind.AVATAR) {
            DEFAULT_MAX_AVATAR_BYTES
        } else {
            DEFAULT_MAX_ATTACHMENT_BYTES
        }
        val maxBytes = savedInstanceState.getLong(STATE_PICK_MAX_BYTES, defaultMax)
        pendingPickTracker.restoreIfEmpty(
            PendingPick(
                kind = kind,
                epoch = epoch,
                chatId = chatId,
                maxAttachmentBytes = maxBytes,
            ),
        )
    }

    override fun flushPendingPickedEvents(activity: MainActivity) {
        pickedEventQueue.flush { bytes ->
            activity.sendPickedEventUtf8(bytes)
        }
    }

    override fun openPhotoPicker(activity: Activity, chatId: String, maxAttachmentBytes: Long) {
        val pick = PendingPick(
            kind = PickKind.PHOTO,
            epoch = cacheManager.currentEpoch(),
            chatId = chatId,
            maxAttachmentBytes = maxAttachmentBytes,
        )
        if (!pendingPickTracker.tryStart(pick)) {
            return
        }
        val intent = if (Build.VERSION.SDK_INT >= 33) {
            val maxLimit = MediaStore.getPickImagesMaxLimit().coerceAtLeast(2)
            val limit = MAX_PICK_PHOTOS.coerceIn(2, maxLimit)
            Intent(MediaStore.ACTION_PICK_IMAGES).apply {
                type = "image/*"
                putExtra(MediaStore.EXTRA_PICK_IMAGES_MAX, limit)
            }
        } else {
            Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "image/*"
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
            }
        }
        launchPicker(activity, intent, REQUEST_PICK_PHOTOS, pick, allowMultipleOnFallback = true)
    }

    override fun openFilePicker(activity: Activity, chatId: String, maxAttachmentBytes: Long) {
        val pick = PendingPick(
            kind = PickKind.FILE,
            epoch = cacheManager.currentEpoch(),
            chatId = chatId,
            maxAttachmentBytes = maxAttachmentBytes,
        )
        if (!pendingPickTracker.tryStart(pick)) {
            return
        }
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }
        launchPicker(activity, intent, REQUEST_PICK_FILES, pick, allowMultipleOnFallback = true)
    }

    override fun openAvatarPicker(activity: Activity, maxAttachmentBytes: Long) {
        val pick = PendingPick(
            kind = PickKind.AVATAR,
            epoch = cacheManager.currentEpoch(),
            chatId = "",
            maxAttachmentBytes = maxAttachmentBytes,
        )
        if (!pendingPickTracker.tryStart(pick)) {
            return
        }
        val intent = if (Build.VERSION.SDK_INT >= 33) {
            Intent(MediaStore.ACTION_PICK_IMAGES).apply {
                type = "image/*"
            }
        } else {
            Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "image/*"
            }
        }
        launchPicker(activity, intent, REQUEST_PICK_AVATAR, pick, allowMultipleOnFallback = false)
    }

    override fun onActivityResult(
        activity: Activity,
        requestCode: Int,
        resultCode: Int,
        data: Intent?,
    ): Boolean {
        if (requestCode != REQUEST_PICK_PHOTOS &&
            requestCode != REQUEST_PICK_FILES &&
            requestCode != REQUEST_PICK_AVATAR
        ) {
            return false
        }

        val pending = pendingPickTracker.consume()
        if (pending == null || resultCode != Activity.RESULT_OK || data == null) {
            return true
        }
        if (!cacheManager.isEpochValid(pending.epoch)) {
            return true
        }

        val uris = extractUris(data)
        if (uris.isEmpty()) {
            return true
        }

        val appContext = activity.applicationContext
        val selectedUris = if (pending.kind == PickKind.AVATAR) listOf(uris.first()) else uris

        for (uri in selectedUris) {
            worker.execute {
                processPickedUri(appContext, pending, uri)
            }
        }
        return true
    }

    override fun clearUploadCache(context: Context) {
        pendingPickTracker.clear()
        // Bump sessionEpoch and clear disk cache first so concurrent worker completions
        // from the old epoch are rejected before draining the delivery queue.
        cacheManager.clearUploadCache(File(context.cacheDir, UPLOADS_DIR))
        pickedEventQueue.clearAndDeleteFiles()
    }

    @Suppress("DEPRECATION")
    private fun launchPicker(
        activity: Activity,
        intent: Intent,
        requestCode: Int,
        pick: PendingPick,
        allowMultipleOnFallback: Boolean = false,
    ) {
        try {
            activity.startActivityForResult(intent, requestCode)
            return
        } catch (e: RuntimeException) {
            Log.w(TAG, "Picker ${intent.action} failed for requestCode=$requestCode: $e")
            if (Build.VERSION.SDK_INT >= 33 && intent.action == MediaStore.ACTION_PICK_IMAGES) {
                val fallback = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "image/*"
                    if (allowMultipleOnFallback) {
                        putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                    }
                }
                try {
                    activity.startActivityForResult(fallback, requestCode)
                    return
                } catch (fallbackErr: RuntimeException) {
                    Log.w(
                        TAG,
                        "Fallback ACTION_OPEN_DOCUMENT failed for requestCode=$requestCode: $fallbackErr",
                    )
                }
            }
        }
        pendingPickTracker.cancel(pick)
        Toast.makeText(activity, MSG_NO_PICKER_APP, Toast.LENGTH_SHORT).show()
    }

    private fun extractUris(data: Intent): List<Uri> {
        val result = ArrayList<Uri>()
        val clip = data.clipData
        if (clip != null && clip.itemCount > 0) {
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i)?.uri?.let { result.add(it) }
            }
        } else {
            data.data?.let { result.add(it) }
        }
        return result
    }

    private fun processPickedUri(
        appContext: Context,
        pending: PendingPick,
        uri: Uri,
    ) {
        if (!cacheManager.isEpochValid(pending.epoch)) {
            return
        }
        val resolver = appContext.contentResolver
        val defaultName = if (pending.kind == PickKind.FILE) "file" else "image.jpg"
        val rawName = queryDisplayName(resolver, uri)
        val safeName = sanitizeFilename(rawName, fallback = defaultName)
        val fallbackMime = if (pending.kind == PickKind.FILE) {
            "application/octet-stream"
        } else {
            "image/jpeg"
        }
        val mime = resolver.getType(uri)?.takeIf { it.isNotBlank() } ?: fallbackMime
        val uploadsDir = File(appContext.cacheDir, UPLOADS_DIR)

        val copyResult = try {
            val stream = resolver.openInputStream(uri)
            if (stream == null) {
                StreamCopyResult.IoError("openInputStream returned null")
            } else {
                stream.use { input ->
                    cacheManager.streamCopyWithLimit(
                        uploadsDir = uploadsDir,
                        capturedEpoch = pending.epoch,
                        input = input,
                        rawFilename = safeName,
                        maxBytes = pending.maxAttachmentBytes,
                    )
                }
            }
        } catch (e: Exception) {
            StreamCopyResult.IoError(e.message ?: e.javaClass.simpleName)
        }

        when (copyResult) {
            is StreamCopyResult.Success -> {
                var finalFile = copyResult.file
                var finalName = safeName
                var finalMime = mime

                if (pending.kind == PickKind.PHOTO &&
                    copyResult.bytesWritten > COMPRESS_MIN_BYTES &&
                    isCompressibleRaster(mime, safeName)
                ) {
                    val compressed = tryCompressToWebp(copyResult.file, uploadsDir, copyResult.bytesWritten)
                    if (compressed != null) {
                        copyResult.file.delete()
                        finalFile = compressed
                        finalName = replaceFileExtension(safeName, ".webp")
                        finalMime = "image/webp"
                    }
                }

                if (!cacheManager.acceptOrDiscardFile(pending.epoch, finalFile)) {
                    return
                }

                mainHandler.post {
                    if (!cacheManager.acceptOrDiscardFile(pending.epoch, finalFile)) {
                        return@post
                    }
                    val payloadJson = when (pending.kind) {
                        PickKind.AVATAR -> serializeAvatarPickedFileEvent(
                            sessionEpoch = pending.epoch,
                            path = finalFile.absolutePath,
                            filename = finalName,
                        )
                        PickKind.PHOTO -> serializeUploadPickedFileEvent(
                            sessionEpoch = pending.epoch,
                            chatId = pending.chatId,
                            path = finalFile.absolutePath,
                            filename = finalName,
                            mimeType = finalMime,
                            mode = "image",
                        )
                        PickKind.FILE -> serializeUploadPickedFileEvent(
                            sessionEpoch = pending.epoch,
                            chatId = pending.chatId,
                            path = finalFile.absolutePath,
                            filename = finalName,
                            mimeType = finalMime,
                            mode = "file",
                        )
                    }
                    pickedEventQueue.enqueueOrDispatch(
                        epoch = pending.epoch,
                        file = finalFile,
                        payloadUtf8 = payloadJson.toByteArray(Charsets.UTF_8),
                    ) { bytes ->
                        MainActivity.currentActive()?.sendPickedEventUtf8(bytes) ?: false
                    }
                }
            }
            is StreamCopyResult.ExceedsLimit -> {
                val msg = "Файл слишком большой (максимум ${formatAttachmentLimitRu(copyResult.limitBytes)})"
                showToastOnMain(appContext, msg)
            }
            StreamCopyResult.StaleEpoch -> {
                // Session changed while copying; temp file was already deleted.
            }
            is StreamCopyResult.IoError -> {
                Log.w(TAG, "Failed to copy picked URI $uri: ${copyResult.message}")
                showToastOnMain(appContext, MSG_READ_FAILED)
            }
        }
    }

    /**
     * Decodes [rawFile], skips animated images, fits long side to [COMPRESS_MAX_PX] without
     * upscaling, and writes lossy WebP q=[COMPRESS_WEBP_QUALITY]. Returns the compressed file
     * only when strictly smaller than [rawBytes], or `null` to fall back to the original.
     */
    private fun tryCompressToWebp(rawFile: File, uploadsDir: File, rawBytes: Long): File? {
        var bitmap: Bitmap? = null
        val webpFile = File(uploadsDir, "upload-${UUID.randomUUID()}.webp")
        return try {
            val source = ImageDecoder.createSource(rawFile)
            val decoded = ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                if (info.isAnimated) {
                    throw AnimatedImageException()
                }
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                val dim = info.size
                val longSide = maxOf(dim.width, dim.height)
                if (longSide > COMPRESS_MAX_PX) {
                    val scale = COMPRESS_MAX_PX.toDouble() / longSide.toDouble()
                    decoder.setTargetSize(
                        (dim.width * scale).roundToInt().coerceAtLeast(1),
                        (dim.height * scale).roundToInt().coerceAtLeast(1),
                    )
                }
            }
            bitmap = decoded
            val compressed = FileOutputStream(webpFile).use { out ->
                decoded.compress(Bitmap.CompressFormat.WEBP_LOSSY, COMPRESS_WEBP_QUALITY, out)
            }
            if (!compressed) {
                webpFile.delete()
                return null
            }
            val webpBytes = webpFile.length()
            if (webpBytes in 1 until rawBytes) {
                webpFile
            } else {
                webpFile.delete()
                null
            }
        } catch (_: AnimatedImageException) {
            webpFile.delete()
            null
        } catch (e: OutOfMemoryError) {
            Log.w(TAG, "Image compression OOM, falling back to original: $e")
            webpFile.delete()
            null
        } catch (e: Exception) {
            Log.w(TAG, "Image compression failed, falling back to original: $e")
            webpFile.delete()
            null
        } finally {
            bitmap?.recycle()
        }
    }

    private fun queryDisplayName(resolver: android.content.ContentResolver, uri: Uri): String? {
        return try {
            resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (idx >= 0) cursor.getString(idx) else null
                } else {
                    null
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "queryDisplayName failed for $uri: $e")
            null
        }
    }

    private fun showToastOnMain(appContext: Context, message: String) {
        mainHandler.post {
            Toast.makeText(appContext, message, Toast.LENGTH_SHORT).show()
        }
    }
}
