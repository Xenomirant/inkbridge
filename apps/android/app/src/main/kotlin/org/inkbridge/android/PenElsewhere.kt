package org.inkbridge.android

/**
 * The pad while the computer's one pen is on another tablet (several tablets in session, the
 * core's `Session.penElsewhere()`): this tablet's strokes don't land until its pen takes the pen
 * back, so it draws no local ink (the core's trail is empty then, and the prediction goes too) and
 * says why in its status line. Pure, so it is tested.
 */
object PenElsewhere {
    /** Added to the status line while the pen is on another tablet. */
    const val HINT = "pen on another tablet"

    /** The status line, with [HINT] while the pen is on another tablet. */
    fun status(line: String, penElsewhere: Boolean): String = if (penElsewhere) "$line · $HINT" else line

    /** The prediction ahead of the tip to draw: none while the pen is on another tablet. */
    fun <T : Any> prediction(prediction: T?, penElsewhere: Boolean): T? = prediction.takeUnless { penElsewhere }
}
