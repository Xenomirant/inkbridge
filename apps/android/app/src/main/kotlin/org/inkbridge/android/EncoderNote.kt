package org.inkbridge.android

/**
 * The computer's video encoder in the pad's detailed status line (the one a tap shows), when the
 * core names it (`LatencyReport.encoder`): only when the picture doesn't come from the computer's
 * usual encoder (the software encoder, or another hardware encoder), which explains a smaller
 * picture or a lower frame rate. A session on the usual encoder, and the short line, show nothing
 * more. Pure, so it is tested.
 */
object EncoderNote {
    /** The status line, with the core's [encoder] note when there is one and the line is [detailed]. */
    fun status(line: String, encoder: String?, detailed: Boolean): String =
        if (!detailed || encoder.isNullOrBlank()) line else "$line · $encoder"
}
