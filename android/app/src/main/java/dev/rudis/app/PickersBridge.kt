package dev.rudis.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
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
import java.lang.ref.WeakReference
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong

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

        const val REQUEST_PICK_PHOTOS = 0x4201
        const val REQUEST_PICK_FILES = 0x4202
        const val REQUEST_PICK_AVATAR = 0x4203

        private const val MSG_NO_PICKER_APP = "На устройстве не найдено приложение для выбора файла"
        private const val MSG_READ_FAILED = "Не удалось открыть выбранный файл"
    }

    private enum class PickKind {
        PHOTO,
        FILE,
        AVATAR,
    }

    private data class PendingPick(
        val kind: PickKind,
        val epoch: Long,
        val chatId: String,
        val maxAttachmentBytes: Long,
    )

    private val cacheManager = UploadCacheManager(initialEpoch = 1L)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val worker: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "rudis-picker-worker").apply { isDaemon = true }
    }

    @Volatile
    private var pendingPick: PendingPick? = null

    override fun openPhotoPicker(activity: Activity, chatId: String, maxAttachmentBytes: Long) {
        pendingPick = PendingPick(
            kind = PickKind.PHOTO,
            epoch = cacheManager.currentEpoch(),
            chatId = chatId,
            maxAttachmentBytes = maxAttachmentBytes,
        )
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
        launchPicker(activity, intent, REQUEST_PICK_PHOTOS)
    }

    override fun openFilePicker(activity: Activity, chatId: String, maxAttachmentBytes: Long) {
        pendingPick = PendingPick(
            kind = PickKind.FILE,
            epoch = cacheManager.currentEpoch(),
            chatId = chatId,
            maxAttachmentBytes = maxAttachmentBytes,
        )
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
        }
        launchPicker(activity, intent, REQUEST_PICK_FILES)
    }

    override fun openAvatarPicker(activity: Activity, maxAttachmentBytes: Long) {
        pendingPick = PendingPick(
            kind = PickKind.AVATAR,
            epoch = cacheManager.currentEpoch(),
            chatId = "",
            maxAttachmentBytes = maxAttachmentBytes,
        )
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
        launchPicker(activity, intent, REQUEST_PICK_AVATAR)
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

        val pending = pendingPick
        pendingPick = null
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
        val activityRef = WeakReference(activity)
        val selectedUris = if (pending.kind == PickKind.AVATAR) listOf(uris.first()) else uris

        for (uri in selectedUris) {
            worker.execute {
                processPickedUri(appContext, activityRef, pending, uri)
            }
        }
        return true
    }

    override fun clearUploadCache(context: Context) {
        pendingPick = null
        cacheManager.clearUploadCache(File(context.cacheDir, UPLOADS_DIR))
    }

    @Suppress("DEPRECATION")
    private fun launchPicker(activity: Activity, intent: Intent, requestCode: Int) {
        try {
            activity.startActivityForResult(intent, requestCode)
        } catch (e: ActivityNotFoundException) {
            pendingPick = null
            Log.w(TAG, "No activity found for picker requestCode=$requestCode: $e")
            Toast.makeText(activity, MSG_NO_PICKER_APP, Toast.LENGTH_SHORT).show()
        }
    }

    private fun extractUris(data: Intent): List<Uri> {
        val result = ArrayList<Uri>()
        val clip = data.clipData
        if (clip != null) {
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
        activityRef: WeakReference<Activity>,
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
                mainHandler.post {
                    if (!cacheManager.acceptOrDiscardFile(pending.epoch, copyResult.file)) {
                        return@post
                    }
                    val payloadJson = when (pending.kind) {
                        PickKind.AVATAR -> serializeAvatarPickedFileEvent(
                            sessionEpoch = pending.epoch,
                            path = copyResult.file.absolutePath,
                            filename = safeName,
                        )
                        PickKind.PHOTO -> serializeUploadPickedFileEvent(
                            sessionEpoch = pending.epoch,
                            chatId = pending.chatId,
                            path = copyResult.file.absolutePath,
                            filename = safeName,
                            mimeType = mime,
                            mode = "image",
                        )
                        PickKind.FILE -> serializeUploadPickedFileEvent(
                            sessionEpoch = pending.epoch,
                            chatId = pending.chatId,
                            path = copyResult.file.absolutePath,
                            filename = safeName,
                            mimeType = mime,
                            mode = "file",
                        )
                    }
                    val mainActivity = activityRef.get() as? MainActivity
                    val dispatched = mainActivity?.sendPickedEventUtf8(
                        payloadJson.toByteArray(Charsets.UTF_8),
                    ) ?: false
                    if (!dispatched) {
                        copyResult.file.delete()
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
