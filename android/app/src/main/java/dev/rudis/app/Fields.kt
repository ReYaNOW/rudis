package dev.rudis.app

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.text.method.PasswordTransformationMethod
import android.text.method.SingleLineTransformationMethod
import android.util.Log
import android.util.TypedValue
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import org.json.JSONArray
import org.json.JSONObject
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * Pure JVM-testable decision for whether Rust-provided text should overwrite an attached
 * `EditText`.
 *
 * - Echoed text (`rustText == lastSentText`) and no-op updates (`rustText == currentText`)
 *   are ignored so active IME composition and held Backspace are never disrupted.
 * - Any remaining difference is a genuine programmatic mutation from Rust (e.g. composer
 *   clear after Send or emoji insertion) and must be applied even during active composing
 *   (the caller restarts IME input when `hasComposing && hasFocus`).
 */
internal fun shouldApplyRustText(
    rustText: String,
    currentText: String,
    lastSentText: String,
): Boolean {
    if (rustText == currentText || rustText == lastSentText) {
        return false
    }
    return true
}

/**
 * Layer-scoped pool of native Android `EditText` overlays above the OpenGL `SurfaceView`.
 *
 * Syncs with `ime_fields` returned by `NativeBridge.nativeFrame`:
 * - Fields absent from the latest frame are detached immediately (and IME hidden if needed).
 * - Auth login/password fields remain attached simultaneously with `AUTOFILL_HINT_USERNAME`
 *   and `AUTOFILL_HINT_PASSWORD` so Android Autofill works natively.
 * - Protects active IME composing spans and held Backspace by never overwriting text with
 *   echoed Rust state.
 * - Clamps multiline composer height to `44..144 dp` (or `min_height_px..max_height_px`).
 */
internal class Fields(
    private val context: Context,
    private val overlay: FrameLayout,
    private var density: Float,
    private val listener: Listener,
) {
    interface Listener {
        fun onTextInput(fieldId: String, text: String, selectionStart: Int, selectionEnd: Int)
        fun onTextSubmit(fieldId: String)
        fun onFieldHeight(fieldId: String, heightPx: Float)
        fun onFieldFocus(fieldId: String, focused: Boolean)
    }

    companion object {
        private const val TAG = "RudisFields"
        private const val DEFAULT_TEXT_SIZE_SP = 15f
        private const val COMPOSER_MIN_HEIGHT_DP = 44f
        private const val COMPOSER_MAX_HEIGHT_DP = 144f
        private const val TEXT_COLOR = 0xFFE6EAF2.toInt()
        private const val HINT_COLOR = 0xFF8C91A3.toInt()
    }

    private class Slot(
        val id: String,
        val view: EditText,
    ) {
        var setting: Boolean = false
        var multiline: Boolean = false
        var lastSentText: String = ""
        var lastInputTypeKey: String = ""
        var lastAutofillKey: String = ""
        var lastFocusedByRust: Boolean = false
        var lastReportedHeightPx: Int = 0
        var minHeightPx: Int = 0
        var maxHeightPx: Int = 0
    }

    private val slots = LinkedHashMap<String, Slot>()
    private val regularFont: Typeface = loadBundledFont(context)
    private var syncingFocus: Boolean = false

    init {
        overlay.isFocusable = true
        overlay.isFocusableInTouchMode = true
    }

    fun updateDensity(newDensity: Float) {
        if (newDensity <= 0f || !newDensity.isFinite() || newDensity == density) return
        density = newDensity
        val padX = (12f * density).roundToInt()
        val padY = (8f * density).roundToInt()
        for (slot in slots.values) {
            slot.view.setTextSize(TypedValue.COMPLEX_UNIT_PX, DEFAULT_TEXT_SIZE_SP * density)
            slot.view.setPadding(padX, padY, padX, padY)
            slot.lastReportedHeightPx = 0
            if (slot.multiline && slot.view.parent != null) {
                reportSoon(slot)
            }
        }
    }

    private fun loadBundledFont(ctx: Context): Typeface = try {
        Typeface.Builder(ctx.assets, "fonts/Inter-Regular.otf").build()
    } catch (e: Exception) {
        Log.w(TAG, "Failed to load bundled Inter-Regular.otf: $e")
        Typeface.DEFAULT
    }

    /** Synchronizes native `EditText` views with the `ime_fields` array from `nativeFrame`. */
    fun sync(imeFields: JSONArray?) {
        val count = imeFields?.length() ?: 0
        if (count == 0) {
            hideAll()
            return
        }

        val activeIds = HashSet<String>(count)
        var anyFocusedInNewFrame = false
        for (i in 0 until count) {
            val obj = imeFields?.optJSONObject(i) ?: continue
            if (obj.optString("id", "").isNotEmpty() && obj.optBoolean("focused", false)) {
                anyFocusedInNewFrame = true
                break
            }
        }

        for (i in 0 until count) {
            val obj = imeFields?.optJSONObject(i) ?: continue
            val id = obj.optString("id", "")
            if (id.isEmpty()) continue
            activeIds.add(id)
            syncField(id, obj, anyFocusedInNewFrame)
        }

        // Detach any fields that are no longer part of the topmost active layer.
        for (slot in slots.values) {
            if (slot.id !in activeIds && slot.view.parent != null) {
                detachSlot(slot, hideIme = !anyFocusedInNewFrame)
            }
        }
    }

    fun hideAll() {
        for (slot in slots.values) {
            if (slot.view.parent != null) {
                detachSlot(slot, hideIme = true)
            }
        }
    }

    private fun syncField(id: String, spec: JSONObject, anyFocusedInNewFrame: Boolean) {
        val slot = slots.getOrPut(id) { createSlot(id) }
        val view = slot.view
        val multiline = spec.optBoolean("multiline", false)
        slot.multiline = multiline

        val inputTypeKey = spec.optString("input_type", "text")
        val imeActionKey = spec.optString("ime_action", "")
        val inputConfigKey = "$inputTypeKey|$multiline|$imeActionKey"
        if (slot.lastInputTypeKey != inputConfigKey) {
            slot.lastInputTypeKey = inputConfigKey
            slot.setting = true
            try {
                applyInputType(view, inputTypeKey, multiline, imeActionKey)
            } finally {
                slot.setting = false
            }
        }

        val autofillKey = spec.optString("autofill_hint", "none")
        if (slot.lastAutofillKey != autofillKey) {
            slot.lastAutofillKey = autofillKey
            applyAutofillHint(view, autofillKey)
        }

        val placeholder = spec.optString("placeholder", "")
        if (view.hint?.toString() != placeholder) {
            view.hint = placeholder
        }

        val x = spec.optDouble("x", 0.0).toFloat().roundToInt()
        val y = spec.optDouble("y", 0.0).toFloat().roundToInt()
        val w = spec.optDouble("w", 1.0).toFloat().roundToInt().coerceAtLeast(1)
        val rawH = spec.optDouble("h", 1.0).toFloat().roundToInt().coerceAtLeast(1)
        val minH = spec.optInt("min_height_px", (COMPOSER_MIN_HEIGHT_DP * density).roundToInt())
            .coerceAtLeast(1)
        val maxH = spec.optInt("max_height_px", (COMPOSER_MAX_HEIGHT_DP * density).roundToInt())
            .coerceAtLeast(minH)
        slot.minHeightPx = minH
        slot.maxHeightPx = maxH
        val h = if (multiline) rawH.coerceIn(minH, maxH) else rawH

        val attach = view.parent == null
        val rustText = spec.optString("text", "")
        syncTextSafely(slot, rustText, attach)

        val currentParams = view.layoutParams as? FrameLayout.LayoutParams
        val needsLayoutUpdate = attach || currentParams == null ||
            currentParams.width != w ||
            currentParams.height != h ||
            currentParams.leftMargin != x ||
            currentParams.topMargin != y

        if (needsLayoutUpdate) {
            val params = FrameLayout.LayoutParams(w, h).apply {
                gravity = Gravity.TOP or Gravity.START
                leftMargin = x
                topMargin = y
            }
            if (attach) {
                overlay.addView(view, params)
            } else {
                view.layoutParams = params
            }
            if (multiline) {
                reportSoon(slot)
            }
        }
        if (view.visibility != View.VISIBLE) {
            view.visibility = View.VISIBLE
        }

        val focused = spec.optBoolean("focused", false)
        if (focused) {
            val needFocus = !slot.lastFocusedByRust || !view.hasFocus()
            slot.lastFocusedByRust = true
            if (needFocus) {
                focusAndShowIme(slot)
            }
        } else {
            val wasFocusedByRust = slot.lastFocusedByRust
            slot.lastFocusedByRust = false
            if (!anyFocusedInNewFrame && (wasFocusedByRust || view.hasFocus())) {
                clearFocusAndHideIme(view)
            }
        }
    }

    /**
     * Never overwrite text when Rust simply echoes the text we already sent (protects
     * active IME composition and held Backspace). Genuine programmatic mutations from Rust
     * (composer clear after Send, emoji picker insertion) are applied even during active
     * composing, followed by `InputMethodManager.restartInput` to drop stale composing spans.
     */
    private fun syncTextSafely(slot: Slot, rustText: String, attach: Boolean) {
        val view = slot.view
        val editable = view.text
        val currentText = editable?.toString() ?: ""
        if (attach) {
            if (currentText != rustText) {
                setViewText(slot, rustText)
            }
            slot.lastSentText = rustText
            return
        }
        val hasComposing = editable != null &&
            BaseInputConnection.getComposingSpanStart(editable) >= 0
        val hasFocus = view.hasFocus()
        if (!shouldApplyRustText(rustText, currentText, slot.lastSentText)) {
            return
        }
        setViewText(slot, rustText)
        slot.lastSentText = rustText
        if (hasComposing && hasFocus) {
            val imm = context.getSystemService(InputMethodManager::class.java)
            imm?.restartInput(view)
        }
    }

    private fun setViewText(slot: Slot, text: String) {
        slot.setting = true
        try {
            slot.view.setText(text)
            slot.view.setSelection(slot.view.text?.length ?: 0)
        } finally {
            slot.setting = false
        }
        if (slot.multiline) {
            reportSoon(slot)
        }
    }

    private fun reportSoon(slot: Slot) {
        if (!slot.multiline) return
        slot.view.post { reportDesiredHeight(slot) }
    }

    private fun reportDesiredHeight(slot: Slot) {
        val view = slot.view
        if (!slot.multiline || view.parent == null) return
        val widthPx = view.width
        if (widthPx <= 0) return
        val layout = view.layout
        val content = if (layout != null) {
            layout.height + view.compoundPaddingTop + view.compoundPaddingBottom
        } else {
            view.measure(
                View.MeasureSpec.makeMeasureSpec(widthPx, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED),
            )
            view.measuredHeight
        }
        val minH = if (slot.minHeightPx > 0) {
            slot.minHeightPx
        } else {
            (COMPOSER_MIN_HEIGHT_DP * density).roundToInt()
        }
        val maxH = if (slot.maxHeightPx >= minH && slot.maxHeightPx > 0) {
            slot.maxHeightPx
        } else {
            (COMPOSER_MAX_HEIGHT_DP * density).roundToInt().coerceAtLeast(minH)
        }
        val desired = content.coerceIn(minH, maxH)
        if (abs(desired - slot.lastReportedHeightPx) <= 1) return
        slot.lastReportedHeightPx = desired
        listener.onFieldHeight(slot.id, desired.toFloat())
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun createSlot(id: String): Slot {
        val view = EditText(context).apply {
            background = null
            includeFontPadding = false
            typeface = regularFont
            setTextSize(TypedValue.COMPLEX_UNIT_PX, DEFAULT_TEXT_SIZE_SP * density)
            setTextColor(TEXT_COLOR)
            setHintTextColor(HINT_COLOR)
            val padX = (12f * density).roundToInt()
            val padY = (8f * density).roundToInt()
            setPadding(padX, padY, padX, padY)
            isFocusableInTouchMode = true
        }
        val slot = Slot(id, view)

        view.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) {
                if (slot.setting) return
                val text = s?.toString() ?: ""
                slot.lastSentText = text
                val rawStart = view.selectionStart.coerceAtLeast(0)
                val rawEnd = view.selectionEnd.coerceAtLeast(0)
                val selStart = minOf(rawStart, rawEnd)
                val selEnd = maxOf(rawStart, rawEnd)
                listener.onTextInput(slot.id, text, selStart, selEnd)
                if (slot.multiline) {
                    reportSoon(slot)
                }
            }
        })

        view.addOnLayoutChangeListener { _, left, _, right, _, oldLeft, _, oldRight, _ ->
            if (!slot.multiline) return@addOnLayoutChangeListener
            val width = right - left
            if (width > 0 && width != oldRight - oldLeft) {
                reportSoon(slot)
            }
        }

        view.setOnFocusChangeListener { _, hasFocus ->
            if (syncingFocus) return@setOnFocusChangeListener
            listener.onFieldFocus(slot.id, hasFocus)
        }

        view.setOnTouchListener { v, event ->
            val action = event.actionMasked
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
                v.parent?.requestDisallowInterceptTouchEvent(false)
            } else if (v.canScrollVertically(-1) || v.canScrollVertically(1)) {
                v.parent?.requestDisallowInterceptTouchEvent(true)
            }
            false
        }

        view.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_DONE ||
                actionId == EditorInfo.IME_ACTION_NEXT ||
                actionId == EditorInfo.IME_ACTION_SEND ||
                actionId == EditorInfo.IME_ACTION_SEARCH ||
                actionId == EditorInfo.IME_ACTION_GO
            ) {
                listener.onTextSubmit(slot.id)
                true
            } else {
                false
            }
        }

        return slot
    }

    private fun applyInputType(
        view: EditText,
        inputTypeKey: String,
        multiline: Boolean,
        imeActionKey: String,
    ) {
        val selStart = view.selectionStart
        val selEnd = view.selectionEnd

        // Set isSingleLine BEFORE inputType so Android's applySingleLine does not strip
        // PasswordTransformationMethod on password fields.
        view.isSingleLine = !multiline
        view.gravity = (if (multiline) Gravity.TOP else Gravity.CENTER_VERTICAL) or Gravity.START
        if (multiline) {
            view.setHorizontallyScrolling(false)
            view.isVerticalScrollBarEnabled = true
            view.overScrollMode = View.OVER_SCROLL_IF_CONTENT_SCROLLS
        }

        val type = when (inputTypeKey) {
            "username" -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            "url" -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            "password" -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            "visible_password" -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
            "search" -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_NORMAL
            "multiline_message" -> InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
            else -> if (multiline) {
                InputType.TYPE_CLASS_TEXT or
                    InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                    InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
            } else {
                InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
            }
        }
        view.inputType = type
        view.transformationMethod = when {
            inputTypeKey == "password" -> PasswordTransformationMethod.getInstance()
            !multiline -> SingleLineTransformationMethod.getInstance()
            else -> null
        }
        // Changing inputType to password can reset typeface to monospace; restore Inter.
        view.typeface = regularFont
        val len = view.text?.length ?: 0
        if (selStart in 0..len && selEnd in 0..len) {
            view.setSelection(selStart, selEnd)
        }

        view.imeOptions = if (multiline) {
            when (imeActionKey) {
                "done" -> EditorInfo.IME_ACTION_DONE
                "next" -> EditorInfo.IME_ACTION_NEXT
                "search" -> EditorInfo.IME_ACTION_SEARCH
                "send" -> EditorInfo.IME_ACTION_SEND
                else -> EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_ENTER_ACTION
            }
        } else {
            when (imeActionKey) {
                "next" -> EditorInfo.IME_ACTION_NEXT
                "done" -> EditorInfo.IME_ACTION_DONE
                "search" -> EditorInfo.IME_ACTION_SEARCH
                "send" -> EditorInfo.IME_ACTION_SEND
                "none" -> EditorInfo.IME_ACTION_NONE
                else -> if (inputTypeKey == "search") {
                    EditorInfo.IME_ACTION_SEARCH
                } else {
                    EditorInfo.IME_ACTION_DONE
                }
            }
        }
    }

    private fun applyAutofillHint(view: EditText, autofillKey: String) {
        when (autofillKey) {
            "username" -> {
                view.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_YES
                view.setAutofillHints(View.AUTOFILL_HINT_USERNAME)
            }
            "password" -> {
                view.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_YES
                view.setAutofillHints(View.AUTOFILL_HINT_PASSWORD)
            }
            "new_username" -> {
                view.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_YES
                view.setAutofillHints("newUsername")
            }
            "new_password" -> {
                view.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_YES
                view.setAutofillHints("newPassword")
            }
            else -> {
                view.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
                view.setAutofillHints(*emptyArray())
            }
        }
    }

    private fun focusAndShowIme(slot: Slot) {
        val view = slot.view
        if (view.parent == null) return
        if (!view.hasFocus()) {
            syncingFocus = true
            try {
                view.requestFocus()
            } finally {
                syncingFocus = false
            }
        }
        view.post {
            if (view.parent == null || !slot.lastFocusedByRust) return@post
            if (!view.hasFocus()) {
                syncingFocus = true
                try {
                    view.requestFocus()
                } finally {
                    syncingFocus = false
                }
            }
            val imm = context.getSystemService(InputMethodManager::class.java)
            imm?.showSoftInput(view, InputMethodManager.SHOW_IMPLICIT)
        }
    }

    private fun clearFocusAndHideIme(view: EditText) {
        if (view.hasFocus()) {
            syncingFocus = true
            try {
                overlay.requestFocus()
                if (view.hasFocus()) {
                    view.clearFocus()
                }
            } finally {
                syncingFocus = false
            }
        }
        val imm = context.getSystemService(InputMethodManager::class.java)
        imm?.hideSoftInputFromWindow(view.windowToken, 0)
    }

    private fun detachSlot(slot: Slot, hideIme: Boolean) {
        val view = slot.view
        val hadFocus = view.hasFocus()
        syncingFocus = true
        try {
            if (hadFocus) {
                overlay.requestFocus()
                if (view.hasFocus()) {
                    view.clearFocus()
                }
                if (hideIme) {
                    val imm = context.getSystemService(InputMethodManager::class.java)
                    imm?.hideSoftInputFromWindow(view.windowToken, 0)
                }
            }
            (view.parent as? ViewGroup)?.removeView(view)
        } finally {
            syncingFocus = false
        }
        slot.lastFocusedByRust = false
        slot.lastReportedHeightPx = 0
    }
}
