package org.inkbridge.android

import android.content.Context
import android.graphics.BlendMode
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.PixelFormat
import android.graphics.PorterDuff
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.graphics.lowlatency.CanvasFrontBufferedRenderer
import org.inkbridge.core.InkSegment
import org.inkbridge.core.InkTrail
import org.inkbridge.core.Session

/**
 * Lowest-latency local ink, drawn over the streamed screen.
 *
 * Uses front-buffered rendering (androidx.graphics): ink goes straight into
 * the buffer the display is scanning out, so it appears on the next refresh
 * instead of after 2–3 frames of buffering. The ink is a bridge only: the
 * core keeps it a short trail behind the pen tip (each piece stays about as
 * long as the measured latency, until the computer's real stroke is under
 * it, then fades within a few frames), and this layer redraws that trail
 * every frame while there is any. Nothing is committed to the
 * multi-buffered layer.
 */
class InkLayer(context: Context, session: Session, enabled: Boolean) {

    /** One straight piece of the prediction ahead of the tip, in view pixels. */
    data class Prediction(val x0: Float, val y0: Float, val x1: Float, val y1: Float, val width: Float)

    /** Everything on the layer at one moment (handed to the render thread). */
    private data class Frame(val trail: List<InkSegment>, val prediction: Prediction?)

    val view = SurfaceView(context).apply {
        // Above the video surface, below the window (where the pen input view lives).
        setZOrderMediaOverlay(true)
        holder.setFormat(PixelFormat.TRANSLUCENT)
    }

    private val trail = InkTrail(session, enabled)
    private var prediction: Prediction? = null
    private var renderer: CanvasFrontBufferedRenderer<Frame>? = null
    private var ticking = false

    /**
     * A faint see-through grey: it shows where the stroke goes without
     * competing with the app's real colours (artists need those exact).
     * Drawn with SRC so overlapping pieces replace each other instead of
     * adding up to darker spots.
     */
    private val ink = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.argb(INK_ALPHA, 128, 128, 128)
        blendMode = BlendMode.SRC
        strokeCap = Paint.Cap.ROUND
        style = Paint.Style.STROKE
    }

    private val callback = object : CanvasFrontBufferedRenderer.Callback<Frame> {
        override fun onDrawFrontBufferedLayer(canvas: Canvas, bufferWidth: Int, bufferHeight: Int, param: Frame) {
            canvas.drawColor(Color.TRANSPARENT, PorterDuff.Mode.CLEAR)
            for (s in param.trail) {
                ink.alpha = (INK_ALPHA * s.alpha).toInt().coerceIn(0, INK_ALPHA)
                ink.strokeWidth = width(s.pressure)
                canvas.drawLine(s.x0, s.y0, s.x1, s.y1, ink)
            }
            param.prediction?.let {
                ink.alpha = INK_ALPHA
                ink.strokeWidth = it.width
                canvas.drawLine(it.x0, it.y0, it.x1, it.y1, ink)
            }
        }

        override fun onDrawMultiBufferedLayer(
            canvas: Canvas,
            bufferWidth: Int,
            bufferHeight: Int,
            params: Collection<Frame>
        ) {
            canvas.drawColor(Color.TRANSPARENT, PorterDuff.Mode.CLEAR)
        }
    }

    private val tick = Runnable {
        ticking = false
        refresh()
    }

    init {
        view.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                renderer = CanvasFrontBufferedRenderer(view, callback)
            }
            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
            override fun surfaceDestroyed(holder: SurfaceHolder) {
                renderer?.release(true)
                renderer = null
            }
        })
    }

    /** The pen, touching, is at `x`, `y` with `pressure`. Call [refresh] after a batch. */
    fun penTo(x: Float, y: Float, pressure: Float) = trail.penTo(x, y, pressure)

    /** The pen lifted: what is left of the trail fades on its own. */
    fun lift() {
        trail.lift()
        prediction = null
    }

    /** The prediction ahead of the tip, or none. Call [refresh] after. */
    fun predict(p: Prediction?) {
        prediction = p
    }

    /**
     * Draws the trail as it is now; keeps redrawing every frame while any is left. While the
     * computer's pen is on another tablet the core's trail is empty and the prediction is not drawn
     * ([PenElsewhere]).
     */
    fun refresh() {
        val shown = trail.visible()
        val ahead = PenElsewhere.prediction(prediction, trail.hidden())
        if (shown.isEmpty() && ahead == null) {
            renderer?.clear() // also drops the frames kept for a commit
            return
        }
        renderer?.renderFrontBufferedLayer(Frame(shown, ahead))
        if (!ticking) {
            ticking = true
            view.postOnAnimation(tick)
        }
    }

    /** Turns local ink on or off (the user's choice, kept by the core's client). */
    fun setEnabled(on: Boolean) {
        trail.setEnabled(on)
        refresh()
    }

    fun clear() {
        trail.clear()
        prediction = null
        view.removeCallbacks(tick)
        ticking = false
        renderer?.clear()
    }

    private companion object {
        const val INK_ALPHA = 90

        /** 1.5 to 10.5 pixels, the same on every client. */
        fun width(pressure: Float) = 1.5f + pressure.coerceIn(0f, 1f) * 9f
    }
}
