package org.inkbridge.android

import org.inkbridge.core.InkbridgeException

/** The status line of the home screen. */
object HomeStatus {
    /**
     * The line while nothing connects: the [notice] (why the last connection failed or session
     * ended) until the next connection, otherwise a hint when there are no paired computers.
     */
    fun idle(notice: String?, hasHosts: Boolean): String =
        notice ?: if (hasHosts) "" else "Start Inkbridge on your computer to get its QR code."

    /** A connection that failed, in the core's own words ("In use by Pad."). */
    fun failure(t: Throwable): String = when (t) {
        is InkbridgeException -> t.message?.takeIf { it.isNotBlank() } ?: "Connection failed."
        else -> "Connection failed: ${t.message}"
    }
}
