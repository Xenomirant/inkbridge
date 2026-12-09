package org.inkbridge.android

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.view.View
import kotlin.math.min

/** A square at ([left], [top]) with sides [side], in pixels. */
data class Square(val left: Float, val top: Float, val side: Float)

/**
 * The scanner's frame: a square in the middle to aim the QR code into, the rest of the camera
 * picture dimmed, and a line saying what to do. Decoding still reads the whole picture, so a
 * code just outside the frame is found too.
 */
class Viewfinder(context: Context) : View(context) {
    private val density = resources.displayMetrics.density
    private val dim = Paint().apply { color = Color.argb(150, 0, 0, 0) }
    private val corners = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        style = Paint.Style.STROKE
        strokeWidth = 4 * density
        strokeCap = Paint.Cap.ROUND
    }
    private val hint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        textSize = 18 * density
        textAlign = Paint.Align.CENTER
    }
    private val path = Path()

    override fun onDraw(canvas: Canvas) {
        val square = frame(width.toFloat(), height.toFloat())
        val frame = RectF(square.left, square.top, square.left + square.side, square.top + square.side)
        // The dimmed surroundings, around the frame.
        canvas.drawRect(0f, 0f, width.toFloat(), frame.top, dim)
        canvas.drawRect(0f, frame.bottom, width.toFloat(), height.toFloat(), dim)
        canvas.drawRect(0f, frame.top, frame.left, frame.bottom, dim)
        canvas.drawRect(frame.right, frame.top, width.toFloat(), frame.bottom, dim)
        val arm = frame.width() * CORNER
        path.reset()
        for ((x, dx) in listOf(frame.left to arm, frame.right to -arm)) {
            for ((y, dy) in listOf(frame.top to arm, frame.bottom to -arm)) {
                path.moveTo(x, y + dy)
                path.lineTo(x, y)
                path.lineTo(x + dx, y)
            }
        }
        canvas.drawPath(path, corners)
        canvas.drawText(HINT, width / 2f, frame.bottom + 40 * density, hint)
    }

    companion object {
        const val HINT = "Point at the QR code on the computer's screen"

        /** The frame's side as a share of the shorter side of the view. */
        const val SIDE = 0.62f

        /** Each corner mark's arm as a share of the frame's side. */
        const val CORNER = 0.14f

        /** The frame in a [width] × [height] view: a centred square, raised a little for the hint. */
        fun frame(width: Float, height: Float): Square {
            val side = min(width, height) * SIDE
            return Square(left = (width - side) / 2, top = (height - side) / 2 - side * RAISE, side = side)
        }

        /** How far the frame sits above the centre, as a share of its side. */
        private const val RAISE = 0.08f
    }
}
