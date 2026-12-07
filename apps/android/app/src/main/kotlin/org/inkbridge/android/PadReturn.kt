package org.inkbridge.android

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
}
