package org.inkbridge.android

import android.os.Build
import android.util.Log
import android.view.MotionEvent
import org.inkbridge.core.PenContact
import org.inkbridge.core.RawPen
import org.inkbridge.core.RawTilt

/**
 * Reads Android stylus events for the core's [org.inkbridge.core.PenInput].
 *
 * Android reports tilt as a polar pair (AXIS_TILT: angle from vertical,
 * AXIS_ORIENTATION: direction the pen top points); the core converts it.
 * Pens without a direction get one from the drawing hand ([direction]).
 */
object StylusMapper {
    /** Pen diagnostics: `adb shell setprop log.tag.InkbridgePen DEBUG`, then `adb logcat -s InkbridgePen`. */
    private const val TAG = "InkbridgePen"

    /** Tilt direction for tablets that don't report one; the hand is set from [Storage.hand]. */
    val direction = TiltDirection()

    fun isStylus(ev: MotionEvent, index: Int): Boolean {
        val t = ev.getToolType(index)
        return t == MotionEvent.TOOL_TYPE_STYLUS || t == MotionEvent.TOOL_TYPE_ERASER
    }

    /** Index of the first stylus pointer, or -1 (fingers are ignored: palm rejection). */
    fun stylusIndex(ev: MotionEvent): Int =
        (0 until ev.pointerCount).firstOrNull { isStylus(ev, it) } ?: -1

    /**
     * All pen events carried by [ev] for pointer [index], in view pixels:
     * the historical (batched) ones first, then the current one. Keeps the
     * pen's full hardware sample rate instead of one sample per frame. The
     * core maps them into the picture and converts the tilt.
     */
    fun samples(ev: MotionEvent, index: Int, contact: PenContact): List<RawPen> {
        val out = ArrayList<RawPen>(ev.historySize + 1)
        for (h in 0 until ev.historySize) out += sample(ev, index, h, contact)
        out += sample(ev, index, -1, contact)
        if (Log.isLoggable(TAG, Log.DEBUG)) {
            Log.d(
                TAG,
                "orientation=${ev.getAxisValue(MotionEvent.AXIS_ORIENTATION, index)} " +
                    "tilt=${ev.getAxisValue(MotionEvent.AXIS_TILT, index)} buttons=${ev.buttonState}",
            )
        }
        return out
    }

    /** One event; `pos = -1` means the current (non-historical) values. */
    fun sample(ev: MotionEvent, index: Int, pos: Int, contact: PenContact): RawPen {
        fun axis(a: Int) = if (pos < 0) ev.getAxisValue(a, index) else ev.getHistoricalAxisValue(a, index, pos)
        val x = if (pos < 0) ev.getX(index) else ev.getHistoricalX(index, pos)
        val y = if (pos < 0) ev.getY(index) else ev.getHistoricalY(index, pos)
        val pressure = if (pos < 0) ev.getPressure(index) else ev.getHistoricalPressure(index, pos)
        val tilt = axis(MotionEvent.AXIS_TILT)
        return RawPen(
            tUs = timestampUs(ev, pos).toULong(),
            x = x,
            y = y,
            pressure = pressure.coerceIn(0f, 1f),
            tilt = RawTilt.Polar(tilt, direction.orientation(axis(MotionEvent.AXIS_ORIENTATION), tilt)),
            rotation = 0f,
            contact = contact,
            eraser = ev.getToolType(index) == MotionEvent.TOOL_TYPE_ERASER,
            barrelButton = isBarrelPressed(ev.buttonState),
        )
    }

    /**
     * Whether a pen button is held. Pens differ in which button they report: the Tab Pen Plus
     * sends BTN_STYLUS2 (BUTTON_STYLUS_SECONDARY); some report the mouse-style BUTTON_SECONDARY.
     * The protocol has one barrel button, so any of them counts.
     */
    fun isBarrelPressed(buttonState: Int): Boolean =
        buttonState and BARREL_BUTTONS != 0

    private const val BARREL_BUTTONS =
        MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_STYLUS_SECONDARY or MotionEvent.BUTTON_SECONDARY

    /** Event time in µs (the same monotonic clock as `SystemClock.uptimeMillis`). */
    fun timestampUs(ev: MotionEvent, pos: Int): Long =
        if (Build.VERSION.SDK_INT >= 34) {
            (if (pos < 0) ev.eventTimeNanos else ev.getHistoricalEventTimeNanos(pos)) / 1_000
        } else {
            (if (pos < 0) ev.eventTime else ev.getHistoricalEventTime(pos)) * 1_000
        }
}
