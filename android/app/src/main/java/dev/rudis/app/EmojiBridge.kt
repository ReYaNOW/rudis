package dev.rudis.app

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Typeface
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.ceil
import kotlin.math.max

/**
 * Fallback emoji rasterizer invoked from Rust (`crates/rudis-android/src/emoji.rs` via JNI).
 *
 * Output format: 20-byte little-endian header `(w, h, baseline, advanceBits, elapsedNs)`
 * followed by `w * h * 4` bytes of premultiplied RGBA (`Bitmap.Config.ARGB_8888`).
 * Kept by `android/app/proguard-rules.pro`.
 */
object EmojiBridge {

    private const val TAG = "RudisEmoji"
    private const val HEADER_BYTES = 20
    private const val MAX_EMOJI_DIMENSION = 512

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        typeface = Typeface.DEFAULT
    }

    private var sharedBitmap: Bitmap? = null
    private val canvas = Canvas()

    @JvmStatic
    @Synchronized
    fun raster(cluster: String?, sizePx: Int): ByteArray? {
        if (cluster.isNullOrEmpty() || sizePx <= 0 || sizePx > MAX_EMOJI_DIMENSION) {
            return null
        }
        return try {
            val startedNs = System.nanoTime()
            paint.textSize = sizePx.toFloat()
            val metrics = paint.fontMetricsInt
            val advance = paint.measureText(cluster)
            val width = max(1, ceil(advance.toDouble()).toInt()).coerceAtMost(MAX_EMOJI_DIMENSION)
            val height = max(1, metrics.descent - metrics.ascent).coerceAtMost(MAX_EMOJI_DIMENSION)
            val baseline = -metrics.ascent

            val neededBytes = width * height * 4
            var bmp = sharedBitmap
            if (bmp == null || bmp.width != width || bmp.height != height) {
                if (bmp != null && bmp.allocationByteCount >= neededBytes) {
                    bmp.reconfigure(width, height, Bitmap.Config.ARGB_8888)
                } else {
                    bmp = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
                    sharedBitmap = bmp
                }
            }
            bmp.eraseColor(0)
            canvas.setBitmap(bmp)
            canvas.drawText(cluster, 0f, baseline.toFloat(), paint)
            canvas.setBitmap(null)

            val out = ByteArray(HEADER_BYTES + neededBytes)
            val buffer = ByteBuffer.wrap(out).order(ByteOrder.LITTLE_ENDIAN)
            buffer.position(HEADER_BYTES)
            bmp.copyPixelsToBuffer(buffer)
            buffer.position(0)
            val elapsedNs = (System.nanoTime() - startedNs).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
            buffer.putInt(width)
            buffer.putInt(height)
            buffer.putInt(baseline)
            buffer.putInt(java.lang.Float.floatToIntBits(advance))
            buffer.putInt(elapsedNs)
            out
        } catch (t: Throwable) {
            Log.w(TAG, "emoji raster failed: $t")
            null
        }
    }
}
