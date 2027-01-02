package dev.rudis.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.util.Log
import android.widget.Toast
import java.io.File
import java.io.FileInputStream
import java.io.IOException
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * Android media export (`MediaStore.Downloads` with `IS_PENDING = 1 -> 0`) and clipboard bridge.
 */
class MediaBridge : MediaDelegate {

    companion object {
        private const val TAG = "RudisMediaBridge"
        private const val COPY_BUFFER_BYTES = 64 * 1024

        private const val MSG_SAVED_TO_DOWNLOADS = "Файл сохранён в Загрузки"
        private const val MSG_SAVE_FAILED = "Не удалось сохранить файл"
        private const val MSG_NO_VIEWER_APP = "На устройстве не найдено приложение для открытия файла"
        private const val MSG_COPIED = "Скопировано"
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val worker: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "rudis-media-worker").apply { isDaemon = true }
    }

    override fun saveToDownloads(
        context: Context,
        localPath: String,
        filename: String,
        mime: String,
    ) {
        val appContext = context.applicationContext
        worker.execute {
            val source = File(localPath)
            val saved = if (!source.isFile) {
                Log.w(TAG, "saveToDownloads: missing source file $localPath")
                false
            } else {
                copyFileToDownloads(appContext, source, filename, mime)
            }
            val toast = if (saved) MSG_SAVED_TO_DOWNLOADS else MSG_SAVE_FAILED
            mainHandler.post {
                Toast.makeText(appContext, toast, Toast.LENGTH_SHORT).show()
            }
        }
    }

    override fun openFile(context: Context, path: String, mime: String) {
        if (path.isBlank()) return
        val resolved = FilesProvider.resolveReadableFile(context, path)
        if (resolved == null || !resolved.isFile) {
            Log.w(TAG, "openFile: no readable file for $path")
            return
        }
        val uri = FilesProvider.uriForFile(context, resolved)
        if (uri == null) {
            Log.w(TAG, "openFile: file outside allowed provider roots: ${resolved.path}")
            return
        }
        val resolvedMime = mime.takeIf { it.isNotBlank() && it != "application/octet-stream" }
            ?: FilesProvider.mimeFor(resolved)
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, resolvedMime)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            if (context !is Activity) {
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
        }
        try {
            context.startActivity(intent)
        } catch (e: ActivityNotFoundException) {
            Log.w(TAG, "openFile: no viewer app for $path ($resolvedMime)")
            mainHandler.post {
                Toast.makeText(context.applicationContext, MSG_NO_VIEWER_APP, Toast.LENGTH_SHORT).show()
            }
        } catch (e: RuntimeException) {
            Log.w(TAG, "openFile failed for $path: $e")
        }
    }

    override fun copyToClipboard(context: Context, text: String) {
        if (text.isEmpty()) return
        val clipboard = context.getSystemService(ClipboardManager::class.java) ?: return
        clipboard.setPrimaryClip(ClipData.newPlainText("Rudis", text))
        if (Build.VERSION.SDK_INT < 33) {
            Toast.makeText(context.applicationContext, MSG_COPIED, Toast.LENGTH_SHORT).show()
        }
    }

    private fun copyFileToDownloads(
        appContext: Context,
        source: File,
        filename: String,
        mime: String,
    ): Boolean {
        val safeName = sanitizeFilename(filename, fallback = "download")
        val resolvedMime = mime.ifBlank { "application/octet-stream" }
        val resolver = appContext.contentResolver

        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, safeName)
            put(MediaStore.MediaColumns.MIME_TYPE, resolvedMime)
            put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }

        var insertedUri: Uri? = null
        return try {
            insertedUri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            if (insertedUri == null) {
                Log.w(TAG, "saveToDownloads: MediaStore.insert returned null for $safeName")
                return false
            }
            FileInputStream(source).use { input ->
                val outStream = resolver.openOutputStream(insertedUri)
                    ?: throw IOException("MediaStore.openOutputStream returned null")
                outStream.use { output ->
                    val buffer = ByteArray(COPY_BUFFER_BYTES)
                    while (true) {
                        val read = input.read(buffer)
                        if (read == -1) break
                        output.write(buffer, 0, read)
                    }
                    output.flush()
                }
            }
            val doneValues = ContentValues().apply {
                put(MediaStore.MediaColumns.IS_PENDING, 0)
            }
            resolver.update(insertedUri, doneValues, null, null)
            true
        } catch (e: Exception) {
            Log.w(TAG, "saveToDownloads failed for $safeName: $e")
            if (insertedUri != null) {
                try {
                    resolver.delete(insertedUri, null, null)
                } catch (deleteErr: Exception) {
                    Log.w(TAG, "Failed to delete pending MediaStore entry: $deleteErr")
                }
            }
            false
        }
    }
}
