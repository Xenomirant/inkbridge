package org.inkbridge.android

import org.inkbridge.core.InkbridgeException

/** The status line of the home screen. */
object HomeStatus {
    private const val TAKEN_OVER_BY = "Taken over by "

    /**
     * The line while nothing connects: the [notice] (why the last connection failed or session
     * ended) until the next connection, otherwise a hint when there are no paired computers.
     */
    fun idle(notice: String?, hasHosts: Boolean): String =
        notice ?: if (hasHosts) "" else "Start Inkbridge on your computer to get its QR code."

    /** While connecting: which computer ([label]) this tablet is trying. */
    fun connecting(label: String, pair: Boolean): String = if (pair) "Pairing with $label…" else "Connecting to $label…"

    /** Over the pad while a lost connection to [computer] is made again. */
    fun reconnecting(computer: String): String = "Connection lost. Reconnecting to $computer…"

    /** A connection that failed, in the core's own words ("In use by Pad."). */
    fun failure(t: Throwable): String = when (t) {
        is InkbridgeException -> t.message?.takeIf { it.isNotBlank() } ?: "Connection failed."
        else -> "Connection failed: ${t.message}"
    }

    /**
     * After another tablet took the computer over: "Pad is using Desk PC now." from the core's
     * end [reason] ("Taken over by Pad.") and the [computer]'s name, or the core's sentence as
     * it is when it reads otherwise.
     */
    fun takenOver(reason: String, computer: String): String {
        val by = reason.removePrefix(TAKEN_OVER_BY).removeSuffix(".").trim()
        return if (reason.startsWith(TAKEN_OVER_BY) && by.isNotEmpty()) "$by is using $computer now." else reason
    }
}
