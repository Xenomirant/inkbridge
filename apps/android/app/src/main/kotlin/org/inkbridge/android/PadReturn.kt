package org.inkbridge.android

import org.inkbridge.core.InkbridgeException

/** What the pad does at a status tick ([PadReturn.tick]). */
sealed interface PadTick {
    /** Back to the home screen, which shows [notice]. */
    data class Leave(val notice: Notice) : PadTick

    /** The connection dropped: the keeper reconnects. */
    data object Reconnecting : PadTick

    /** The session runs: show its figures. */
    data object Running : PadTick
}

/** When the pad shows again, and when it must not. */
object PadReturn {
    /**
     * Whether the home screen reopens the pad: a live session [hasSession] whose pad is gone,
     * on a home screen that is the task's [root] (one a pairing link opened above the pad is
     * not) and is not [busy] connecting.
     */
    fun reopenFromHome(root: Boolean, busy: Boolean, hasSession: Boolean): Boolean = root && !busy && hasSession

    /**
     * Whether a pad built around the session [own] is stale: the [live] session replaced or
     * ended it while the pad was hidden, so it must not show again.
     */
    fun isStale(own: Any?, live: Any?): Boolean = own !== live

    /**
     * What the pad does at [nowMs]: once another tablet took the computer over
     * ([takenOverNotice], the core's line for the home screen), it leaves with that line for
     * [Notice.TAKEN_OVER_MS], and its keeper stops with it rather than fight for the computer.
     * Otherwise it waits while the session is not [connected] (the keeper reconnects) or runs.
     */
    fun tick(takenOverNotice: String?, connected: Boolean, nowMs: Long): PadTick = when {
        takenOverNotice != null -> PadTick.Leave(Notice.takenOver(takenOverNotice, nowMs))
        !connected -> PadTick.Reconnecting
        else -> PadTick.Running
    }

    /**
     * Whether a pad the app tried to bring back after a restart is given up for good when the
     * attempt [failed]: another tablet is using the computer (the core's Busy), so the next start
     * doesn't try again; getting it back is the user's tap. Other failures (no network yet) leave
     * the pad to bring back at the next start.
     */
    fun forgetAfterFailedRestore(failed: Throwable): Boolean = failed is InkbridgeException.Busy

    /**
     * Whether the pad to bring back after a restart is forgotten when the user cancels a
     * connection: yes if the cancelled one was bringing it back (not [tapped] by the user), so the
     * next start doesn't try again. Cancelling a tap leaves it as it was.
     */
    fun forgetAfterCancelledRestore(tapped: Boolean): Boolean = !tapped
}
