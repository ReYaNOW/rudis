package dev.rudis.app

import android.graphics.fonts.FontStyle
import android.graphics.fonts.SystemFonts
import java.io.File

/**
 * Enumerates regular upright system fallback fonts for `rudis-text`,
 * filtering out heavy `.ttc` collections (> 15 MB) to keep RAM usage low.
 */
object SystemFontsBridge {

    /** Maximum allowed size for `.ttc` font collections (15 MiB). */
    const val MAX_TTC_BYTES: Long = 15L * 1024L * 1024L

    @JvmStatic
    fun listPaths(): Array<String> {
        val fonts = runCatching { SystemFonts.getAvailableFonts() }.getOrElse { return emptyArray() }
        val out = ArrayList<String>()
        val seen = HashSet<String>()
        for (font in fonts) {
            val file = font.file ?: continue
            val style = font.style
            if (style.weight != FontStyle.FONT_WEIGHT_NORMAL ||
                style.slant != FontStyle.FONT_SLANT_UPRIGHT
            ) {
                continue
            }
            if (!shouldIncludeFontFile(file)) {
                continue
            }
            val path = file.absolutePath
            if (seen.add(path)) {
                out.add(path)
            }
        }
        return out.toTypedArray()
    }

    internal fun shouldIncludeFontFile(file: File): Boolean {
        if (!file.isFile) return false
        if (file.name.endsWith(".ttc", ignoreCase = true) && file.length() > MAX_TTC_BYTES) {
            return false
        }
        return true
    }
}
