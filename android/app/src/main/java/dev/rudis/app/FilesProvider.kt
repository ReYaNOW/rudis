package dev.rudis.app

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import java.io.BufferedInputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileNotFoundException
import java.io.IOException
import java.net.URLConnection
import java.util.Locale

/**
 * Unexported read-only [ContentProvider] serving cached attachments and picker copies to external
 * viewers via temporary `FLAG_GRANT_READ_URI_PERMISSION` grants from [MediaBridge.openFile].
 *
 * Only files strictly inside the allowlisted cache/attachment/upload directories are readable;
 * secrets (`files/keystore_secrets`), app state, and path traversal attempts are always rejected.
 */
class FilesProvider : ContentProvider() {

    companion object {
        private const val AUTHORITY_SUFFIX = ".files"

        private const val ROOT_ATTACHMENTS = "attachments"
        private const val ROOT_CACHE = "cache"
        private const val ROOT_UPLOADS = "uploads"
        private const val ROOT_CACHE_UPLOADS = "cache_uploads"
        private const val ROOT_CACHE_ATTACHMENTS = "cache_attachments"

        fun authority(context: Context): String = "${context.packageName}$AUTHORITY_SUFFIX"

        private fun allowedRoots(context: Context): List<Pair<String, File>> {
            val roots = ArrayList<Pair<String, File>>(5)
            context.filesDir?.let { filesDir ->
                roots.add(ROOT_ATTACHMENTS to File(filesDir, "attachments"))
                roots.add(ROOT_CACHE to File(filesDir, "cache"))
                roots.add(ROOT_UPLOADS to File(filesDir, "uploads"))
            }
            context.cacheDir?.let { cacheDir ->
                roots.add(ROOT_CACHE_UPLOADS to File(cacheDir, PickersBridge.UPLOADS_DIR))
                roots.add(ROOT_CACHE_ATTACHMENTS to File(cacheDir, "attachments"))
            }
            return roots
        }

        private fun rootDirForKey(context: Context, rootKey: String): File? =
            allowedRoots(context).firstOrNull { it.first == rootKey }?.second

        /**
         * Builds a `content://<packageName>.files/...` URI for [file] if and only if [file]
         * resolves strictly inside one of the allowlisted directories.
         */
        fun uriForFile(context: Context, file: File): Uri? {
            if (!file.isFile) return null
            val candPath = try {
                file.canonicalPath
            } catch (_: IOException) {
                return null
            }
            for ((rootKey, baseDir) in allowedRoots(context)) {
                val basePath = try {
                    baseDir.canonicalPath
                } catch (_: IOException) {
                    continue
                }
                val prefix = if (basePath.endsWith(File.separator)) basePath else "$basePath${File.separator}"
                if (candPath.startsWith(prefix)) {
                    val rel = candPath.substring(prefix.length)
                    val segments = rel.split(File.separatorChar).filter { it.isNotEmpty() }
                    if (segments.isEmpty() || segments.any { !isSafeSegment(it) }) {
                        return null
                    }
                    val builder = Uri.Builder()
                        .scheme("content")
                        .authority(authority(context))
                        .appendPath(rootKey)
                    for (seg in segments) {
                        builder.appendPath(seg)
                    }
                    return builder.build()
                }
            }
            return null
        }

        /**
         * Resolves either an absolute path inside an allowlisted root or a relative/flat filename
         * inside the allowlisted cache/attachment/upload directories.
         */
        fun resolveReadableFile(context: Context, pathOrName: String): File? {
            if (pathOrName.isBlank() || pathOrName.indexOf('\u0000') >= 0) return null
            val direct = File(pathOrName)
            if (direct.isAbsolute) {
                if (!direct.isFile) return null
                return if (allowedRoots(context).any { (_, dir) -> isInsideDir(dir, direct) }) {
                    direct
                } else {
                    null
                }
            }

            val normalized = pathOrName.replace('\\', '/').trimStart('/')
            val segments = normalized.split('/').filter { it.isNotEmpty() }
            if (segments.isEmpty() || segments.any { !isSafeSegment(it) }) {
                return null
            }

            // First try explicit root prefix (e.g. "attachments/foo.pdf" or "cache/bar.png").
            if (segments.size >= 2) {
                val explicitRoot = rootDirForKey(context, segments[0])
                if (explicitRoot != null) {
                    val candidate = resolveSegments(explicitRoot, segments.subList(1, segments.size))
                    if (candidate != null && candidate.isFile) {
                        return candidate
                    }
                }
            }

            // Otherwise search each allowlisted root in priority order.
            for ((_, baseDir) in allowedRoots(context)) {
                val candidate = resolveSegments(baseDir, segments)
                if (candidate != null && candidate.isFile) {
                    return candidate
                }
            }
            return null
        }

        fun mimeFor(name: String?): String {
            if (name != null) {
                val dot = name.lastIndexOf('.')
                if (dot >= 0 && dot + 1 < name.length) {
                    val ext = name.substring(dot + 1).lowercase(Locale.ROOT)
                    val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
                    if (!mime.isNullOrBlank()) {
                        return mime
                    }
                }
            }
            return "application/octet-stream"
        }

        fun mimeFor(file: File?): String {
            if (file == null) return "application/octet-stream"
            val byName = mimeFor(file.name)
            if (byName != "application/octet-stream") {
                return byName
            }
            return sniff(file)
        }

        private fun sniff(file: File): String {
            return try {
                BufferedInputStream(FileInputStream(file)).use { input ->
                    input.mark(64)
                    val guessed = URLConnection.guessContentTypeFromStream(input)
                    if (!guessed.isNullOrBlank()) {
                        return guessed
                    }
                    input.reset()
                    val head = ByteArray(8)
                    val read = input.read(head)
                    if (read >= 4 &&
                        head[0] == '%'.code.toByte() &&
                        head[1] == 'P'.code.toByte() &&
                        head[2] == 'D'.code.toByte() &&
                        head[3] == 'F'.code.toByte()
                    ) {
                        return "application/pdf"
                    }
                    if (read >= 4 &&
                        head[0] == 'P'.code.toByte() &&
                        head[1] == 'K'.code.toByte() &&
                        (head[2] == 3.toByte() || head[2] == 5.toByte() || head[2] == 7.toByte())
                    ) {
                        return "application/zip"
                    }
                    "application/octet-stream"
                }
            } catch (_: IOException) {
                "application/octet-stream"
            }
        }

        private fun fileForUri(context: Context?, uri: Uri?): File? {
            if (context == null || uri == null) return null
            if (uri.authority != authority(context)) return null
            val segments = uri.pathSegments ?: return null
            if (segments.isEmpty() || segments.any { !isSafeSegment(it) }) return null

            if (segments.size == 1) {
                val flatName = segments[0]
                for ((_, baseDir) in allowedRoots(context)) {
                    val candidate = File(baseDir, flatName)
                    if (isInsideDir(baseDir, candidate) && candidate.isFile) {
                        return candidate
                    }
                }
                return null
            }

            val baseDir = rootDirForKey(context, segments[0]) ?: return null
            val candidate = resolveSegments(baseDir, segments.subList(1, segments.size))
            return if (candidate != null && candidate.isFile) candidate else null
        }

        private fun resolveSegments(baseDir: File, segments: List<String>): File? {
            if (segments.isEmpty()) return null
            var current = baseDir
            for (seg in segments) {
                if (!isSafeSegment(seg)) return null
                current = File(current, seg)
            }
            return if (isInsideDir(baseDir, current)) current else null
        }

        private fun isInsideDir(dir: File, candidate: File): Boolean {
            return try {
                val dirPath = dir.canonicalPath
                val candPath = candidate.canonicalPath
                val prefix = if (dirPath.endsWith(File.separator)) dirPath else "$dirPath${File.separator}"
                candPath.startsWith(prefix)
            } catch (_: IOException) {
                false
            }
        }

        internal fun isSafeSegment(segment: String): Boolean =
            segment.isNotEmpty() &&
                segment != "." &&
                segment != ".." &&
                segment.indexOf('/') < 0 &&
                segment.indexOf('\\') < 0 &&
                segment.indexOf('\u0000') < 0
    }

    override fun onCreate(): Boolean = true

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") {
            throw FileNotFoundException("read-only provider")
        }
        val file = fileForUri(context, uri)
            ?: throw FileNotFoundException("no such file")
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun getType(uri: Uri): String = mimeFor(fileForUri(context, uri))

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? {
        val file = fileForUri(context, uri) ?: return null
        val columns = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        val cursor = MatrixCursor(columns, 1)
        val row = arrayOfNulls<Any>(columns.size)
        for (i in columns.indices) {
            row[i] = when (columns[i]) {
                OpenableColumns.DISPLAY_NAME -> file.name
                OpenableColumns.SIZE -> file.length()
                else -> null
            }
        }
        cursor.addRow(row)
        return cursor
    }

    override fun insert(uri: Uri, values: ContentValues?): Uri {
        throw UnsupportedOperationException("read only")
    }

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int {
        throw UnsupportedOperationException("read only")
    }

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int {
        throw UnsupportedOperationException("read only")
    }
}
