package org.inkbridge.android

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.os.Build
import android.view.MotionEvent
import android.view.View
import androidx.input.motionprediction.MotionEventPredictor
import kotlin.math.hypot
import org.inkbridge.core.PenContact
import org.inkbridge.core.PenInput
import org.inkbridge.core.RawFinger
import org.inkbridge.core.Session

/**
 * Full-screen writing surface. Captures the stylus at full sample rate,
 * sends every sample to the computer immediately, and draws local ink so
 * writing feels instant (M2 replaces this with front-buffered rendering and
 * the streamed desktop underneath).
 *
 * The active area keeps the computer screen's aspect ratio (letterboxed), so
 * strokes are never stretched.
 */
class PenPadView(context: Context, private val session: Session) : View(context) {

    private companion object {

        /** Longest predicted extension drawn ahead of the pen tip. */
        const val MAX_PREDICTION_MM = 3f
    }

    /** Where the computer's picture is in this view (the core decides). */
    private val area = RectF()
    private var ink: Bitmap? = null
    private var inkCanvas: Canvas? = null
    private val inkPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.rgb(60, 120, 255)
        strokeCap = Paint.Cap.ROUND
        style = Paint.Style.STROKE
    }
    private val framePaint = Paint().apply {
        color = Color.argb(90, 128, 128, 128)
        style = Paint.Style.STROKE
        strokeWidth =
            3f
    }
    private var lastX = Float.NaN
    private var lastY = Float.NaN

    private val pxPerMm = resources.displayMetrics.xdpi / 25.4f

    /** Pen and fingers, handled by the core like on every client. */
    private val input = PenInput(session)

    /**
     * One-finger touch (the "Touch" chip): where the computer takes real
     * touch, a finger touches it directly while no pen is near.
     */
    var fingerTouch = true
        set(v) {
            field = v
            input.setFingerTouch(v)
        }

    /** Called whenever the active (letterboxed) area moves or resizes. */
    var onAreaChanged: ((RectF) -> Unit)? = null

    /**
     * With video, the pad is a transparent layer over the computer's screen
     * and local ink is only a bridge until the real ink arrives: a short
     * trail behind the pen tip ([InkLayer]).
     */
    var videoMode = false
        set(v) {
            field = v
            setBackgroundColor(if (v) Color.TRANSPARENT else Color.rgb(250, 250, 250))
        }

    init {
        setBackgroundColor(Color.rgb(250, 250, 250))
        isFocusable = true
    }

    /** Front-buffered ink over the video (video mode only). */
    var inkLayer: InkLayer? = null

    /** Predicts where the pen tip will be next, to draw slightly ahead of it. */
    private val predictor: MotionEventPredictor by lazy { MotionEventPredictor.newInstance(this) }

    fun clearInk() {
        ink?.eraseColor(Color.TRANSPARENT)
        invalidate()
        inkLayer?.clear()
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        if (w <= 0 || h <= 0) return
        layoutArea()
        ink = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888).also { inkCanvas = Canvas(it) }
        // Rotation or resize: let the computer pick the matching desktop region.
        runCatching { session.sendViewport(w.toUInt(), h.toUInt()) }
    }

    /** Called when the computer maps a different desktop region. */
    fun onHostRegion(x: Int, y: Int, width: UInt, height: UInt) {
        val r = RectF(x.toFloat(), y.toFloat(), x.toFloat() + width.toFloat(), y.toFloat() + height.toFloat())
        if (r == region) return
        region = r
        layoutArea() // also resets any view-gesture preview
        clearInk()
    }

    /** The desktop region currently shown (desktop pixels). */
    private var region = RectF()

    fun activeArea(): RectF = RectF(area)
    fun shownRegion(): RectF = RectF(region)

    /**
     * Zoomable view: while on, two fingers move and zoom the tablet's view
     * of the desktop instead of scrolling/zooming inside apps.
     */
    var viewMode = false
        set(v) {
            field = v
            endViewGesture(commit = false)
            input.fingersCancelled(nowUs())
        }

    /** Live preview while a view gesture runs: the view being selected (desktop px). */
    var onViewPreview: ((RectF) -> Unit)? = null

    private var viewStart: RectF? = null
    private var viewDraft: RectF? = null
    private var viewPidA = -1
    private var viewPidB = -1
    private var viewC0x = 0f
    private var viewC0y = 0f
    private var viewD0 = 1f

    /** Two-finger pan + pinch of the view: the desktop point under the fingers stays under them. */
    private fun onViewFingers(ev: MotionEvent): Boolean {
        val action = ev.actionMasked
        if (action == MotionEvent.ACTION_CANCEL) {
            endViewGesture(commit = false)
            return true
        }
        val fingers = (0 until ev.pointerCount).filter {
            ev.getToolType(it) == MotionEvent.TOOL_TYPE_FINGER &&
                !((action == MotionEvent.ACTION_POINTER_UP || action == MotionEvent.ACTION_UP) && it == ev.actionIndex)
        }
        if (viewStart == null) {
            if (fingers.size >= 2 && region.width() > 0f) {
                viewPidA = ev.getPointerId(fingers[0])
                viewPidB = ev.getPointerId(fingers[1])
                viewC0x = (ev.getX(fingers[0]) + ev.getX(fingers[1])) / 2
                viewC0y = (ev.getY(fingers[0]) + ev.getY(fingers[1])) / 2
                viewD0 =
                    hypot(
                        ev.getX(fingers[1]) - ev.getX(fingers[0]),
                        ev.getY(fingers[1]) - ev.getY(fingers[0])
                    ).coerceAtLeast(1f)
                viewStart = RectF(region)
            }
            return true
        }
        val ia = ev.findPointerIndex(viewPidA)
        val ib = ev.findPointerIndex(viewPidB)
        // Both fingers still down (`fingers` holds only valid, distinct indices).
        if (ia !in fingers || ib !in fingers) {
            endViewGesture(commit = true)
            return true
        }
        val start = viewStart ?: return true
        val cx = (ev.getX(ia) + ev.getX(ib)) / 2
        val cy = (ev.getY(ia) + ev.getY(ib)) / 2
        val d = hypot(ev.getX(ib) - ev.getX(ia), ev.getY(ib) - ev.getY(ia)).coerceAtLeast(1f)
        // Spreading the fingers zooms in (smaller view), pinching zooms out.
        val w = start.width() * viewD0 / d
        val h = w * start.height() / start.width()
        // Desktop point that was under the starting centroid…
        val px = start.left + (viewC0x - area.left) / area.width() * start.width()
        val py = start.top + (viewC0y - area.top) / area.height() * start.height()
        // …placed under the current centroid.
        val left = px - (cx - area.left) / area.width() * w
        val top = py - (cy - area.top) / area.height() * h
        val draft = RectF(left, top, left + w, top + h)
        viewDraft = draft
        onViewPreview?.invoke(draft)
        return true
    }

    private fun endViewGesture(commit: Boolean) {
        val draft = viewDraft
        viewStart = null
        viewDraft = null
        if (commit && draft != null) {
            runCatching {
                session.requestView(
                    draft.left.toInt(),
                    draft.top.toInt(),
                    draft.width().toUInt(),
                    draft.height().toUInt()
                )
            }
        } else {
            layoutArea() // drop the preview
        }
    }

    /** Asks for the whole display (the "Fit" button). */
    fun fitWholeDisplay() {
        val h = session.host()
        runCatching { session.requestView(h.displayX, h.displayY, h.displayWidth, h.displayHeight) }
    }

    /** The largest area with the region's aspect, centred (letterboxed). */
    private fun layoutArea() {
        val w = width.toFloat()
        val h = height.toFloat()
        if (w <= 0f || h <= 0f) return
        input.setView(w, h, pxPerMm)
        val a = input.area()
        area.set(a.x, a.y, a.x + a.width, a.y + a.height)
        onAreaChanged?.invoke(RectF(area))
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        canvas.drawRect(area, framePaint)
        ink?.let { canvas.drawBitmap(it, 0f, 0f, null) }
    }

    /** The pen touched the pad (to get the controls out of the way). */
    var onPenDown: (() -> Unit)? = null

    override fun onTouchEvent(ev: MotionEvent): Boolean {
        val i = StylusMapper.stylusIndex(ev)
        if (i < 0) return onFingers(ev)
        val action = ev.actionMasked
        val contact = StylusMapper.contact(action, ev.actionIndex, i) ?: return true
        val landed = action == MotionEvent.ACTION_DOWN ||
            (action == MotionEvent.ACTION_POINTER_DOWN && ev.actionIndex == i)
        if (landed) {
            onPenDown?.invoke()
            requestUnbufferedDispatch(ev) // full sample rate, no 60 Hz batching
        }
        // The core cancels any finger gesture when the pen touches.
        input.pen(StylusMapper.samples(ev, i, contact))
        // Lifted: a pen with hover reports it within the core's grace; one
        // without hover reports nothing more and is away after the grace.
        val lifted = action == MotionEvent.ACTION_UP ||
            (action == MotionEvent.ACTION_POINTER_UP && ev.actionIndex == i)
        if (lifted) input.penAway()
        if (inkLayer != null) predictor.record(ev)
        drawLocal(ev, i, contact)
        drawPrediction(ev, i, contact)
        inkLayer?.refresh()
        return true
    }

    /**
     * Fingers, handed to the core: where the computer has real touch and no
     * pen was near for a second, every finger touches it directly;
     * otherwise two fingers reach it as real touch where it has it (it pans,
     * zooms and rotates), or as a scroll or a pinch. Then a single finger or
     * a resting palm does nothing.
     */
    private fun onFingers(ev: MotionEvent): Boolean {
        if (viewMode) return onViewFingers(ev)
        val action = ev.actionMasked
        val t = StylusMapper.timestampUs(ev, -1).toULong()
        if (action == MotionEvent.ACTION_CANCEL) {
            input.fingersCancelled(t)
            return true
        }
        val leaving = if (action == MotionEvent.ACTION_POINTER_UP ||
            action == MotionEvent.ACTION_UP
        ) {
            ev.actionIndex
        } else {
            -1
        }
        // A rejected palm leaves with FLAG_CANCELED (Android 13+): that
        // finger is cancelled, not lifted, so it never clicks.
        if (leaving >= 0 && ev.getToolType(leaving) == MotionEvent.TOOL_TYPE_FINGER && cancelled(ev)) {
            input.fingerCancelled(ev.getPointerId(leaving).toUInt(), t)
        }
        val touching = (0 until ev.pointerCount)
            .filter { ev.getToolType(it) == MotionEvent.TOOL_TYPE_FINGER && it != leaving }
            .map { RawFinger(ev.getPointerId(it).toUInt(), ev.getX(it), ev.getY(it)) }
        input.fingers(touching, t)
        // A direct touch drags on the computer's screen: no 60 Hz batching.
        // A palm resting while writing keeps it, so it doesn't crowd the pen.
        if (action == MotionEvent.ACTION_DOWN && input.touchingDirectly()) requestUnbufferedDispatch(ev)
        return true
    }

    /** The OS cancelled the pointer going up (reported on Android 13 and later). */
    private fun cancelled(ev: MotionEvent): Boolean = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
        (ev.flags and MotionEvent.FLAG_CANCELED) != 0

    private fun nowUs(): ULong = (android.os.SystemClock.uptimeMillis() * 1000).toULong()

    override fun onHoverEvent(ev: MotionEvent): Boolean {
        val i = StylusMapper.stylusIndex(ev)
        if (i < 0) return false
        when (ev.actionMasked) {
            MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE ->
                input.pen(StylusMapper.samples(ev, i, PenContact.HOVER))

            // Android ends hover just before a pen-down: the core waits a moment.
            MotionEvent.ACTION_HOVER_EXIT -> input.penAway()
        }
        return true
    }

    /** A short predicted extension beyond the last real point (video mode only). */
    private fun drawPrediction(ev: MotionEvent, i: Int, contact: PenContact) {
        val front = inkLayer ?: return
        front.predict(null)
        if (contact != PenContact.CONTACT || lastX.isNaN() || ev.getToolType(i) == MotionEvent.TOOL_TYPE_ERASER) return
        val predicted = predictor.predict() ?: return
        try {
            val pi = predicted.findPointerIndex(ev.getPointerId(i))
            if (pi < 0) return
            var dx = predicted.getX(pi) - lastX
            var dy = predicted.getY(pi) - lastY
            val len = kotlin.math.hypot(dx, dy)
            if (len < 0.5f) return
            // Cap the guess: a sudden turn must never fling ink away.
            val max = MAX_PREDICTION_MM * resources.displayMetrics.xdpi / 25.4f
            if (len > max) {
                dx *= max / len
                dy *= max / len
            }
            val w = 1.5f + ev.getPressure(i).coerceIn(0f, 1f) * 9f
            front.predict(InkLayer.Prediction(lastX, lastY, lastX + dx, lastY + dy, w))
        } finally {
            predicted.recycle()
        }
    }

    private fun drawLocal(ev: MotionEvent, i: Int, contact: PenContact) {
        val front = inkLayer
        if (contact != PenContact.CONTACT) {
            lastX = Float.NaN
            front?.lift()
            return
        }
        val c = inkCanvas
        if (front == null && c == null) return
        val eraser = ev.getToolType(i) == MotionEvent.TOOL_TYPE_ERASER
        inkPaint.color = if (eraser) Color.rgb(250, 250, 250) else Color.rgb(60, 120, 255)
        for (h in 0..ev.historySize) {
            val x = if (h < ev.historySize) ev.getHistoricalX(i, h) else ev.getX(i)
            val y = if (h < ev.historySize) ev.getHistoricalY(i, h) else ev.getY(i)
            val p = if (h < ev.historySize) ev.getHistoricalPressure(i, h) else ev.getPressure(i)
            if (front != null) {
                // Video mode: the trail, drawn straight into the front buffer
                // (no local ink while erasing).
                if (!eraser) front.penTo(x, y, p)
            } else if (!lastX.isNaN()) {
                inkPaint.strokeWidth = if (eraser) 40f else 1.5f + p.coerceIn(0f, 1f) * 9f
                c?.drawLine(lastX, lastY, x, y, inkPaint)
            }
            lastX = x
            lastY = y
        }
        if (front == null) invalidate()
    }
}
