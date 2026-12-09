package org.inkbridge.android

import org.inkbridge.core.InkbridgeException

/**
 * A line for the home screen: why the last connection failed or session ended. It shows until
 * the next connection, or until [untilMs] (on the clock the app passes as `nowMs`) has passed.
 */
data class Notice(val text: String, val untilMs: Long = Long.MAX_VALUE) {
    /** Whether the line still shows at [nowMs]. */
    fun shownAt(nowMs: Long): Boolean = nowMs < untilMs

    companion object {
        /**
         * How long "iPad is using Desk PC now." shows. After a few minutes it may no longer be
         * true (the other tablet may have left), and the computer's card is there to tap anyway.
         */
        const val TAKEN_OVER_MS = 5 * 60 * 1000L

        /** The core's line after another tablet took the computer over, for [TAKEN_OVER_MS]. */
        fun takenOver(text: String, nowMs: Long): Notice = Notice(text, nowMs + TAKEN_OVER_MS)
    }
}

/** The status line of the home screen. */
object HomeStatus {
    /**
     * The line while nothing connects at [nowMs]: the [notice] while it shows, otherwise a hint
     * when there are no paired computers, or when the cable waits for a tap because the user left
     * the pad ([cablePaused]).
     */
    fun idle(notice: Notice?, nowMs: Long, hasHosts: Boolean, cablePaused: Boolean = false): String =
        notice?.takeIf { it.shownAt(nowMs) }?.text
            ?: when {
                !hasHosts -> "Start Inkbridge on your computer to get its QR code."
                cablePaused -> CABLE_PAUSED
                else -> ""
            }

    /** The hint while the cable connects nothing by itself ([org.inkbridge.core.Client.pauseCable]). */
    const val CABLE_PAUSED = "Tap a computer to connect again."

    /** How long after [nowMs] the line changes by itself ([notice] expires), or null if it doesn't. */
    fun changesIn(notice: Notice?, nowMs: Long): Long? =
        notice?.takeIf { it.untilMs != Long.MAX_VALUE && it.shownAt(nowMs) }?.let { it.untilMs - nowMs }

    /** While connecting: which computer ([label]) this tablet is trying. */
    fun connecting(label: String, pair: Boolean): String = if (pair) "Pairing with $label…" else "Connecting to $label…"

    /**
     * Under [connecting] when the computer hasn't answered for a few seconds (ADR-0017): its
     * firewall may keep this tablet out, but the computer can reach the tablet once its user
     * types [code] there.
     */
    fun tabletCode(code: String): String =
        "No answer from the computer yet: its firewall may block this tablet.\n" +
            "On the computer, enter this code in Inkbridge's pairing window:\n\n$code\n\n" +
            "(or run: inkbridge-host --tablet-code $code)"

    /** Over the pad while a lost connection to [computer] is made again. */
    fun reconnecting(computer: String): String = "Connection lost. Reconnecting to $computer…"

    /** A connection that failed, in the core's own words ("In use by Pad."). */
    fun failure(t: Throwable): String = when (t) {
        is InkbridgeException -> t.message?.takeIf { it.isNotBlank() } ?: "Connection failed."
        else -> "Connection failed: ${t.message}"
    }
}
