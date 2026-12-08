package org.inkbridge.android

import kotlin.concurrent.thread
import org.inkbridge.core.Session

/** The one live session, shared between the connect screen and the pad. */
object SessionHolder {
    @Volatile
    var session: Session? = null

    /** Why the last connection failed or session ended, for the home screen ([HomeStatus.idle]). */
    @Volatile
    var notice: Notice? = null

    /** Ends the current session in the background (disconnect briefly blocks). */
    fun close() {
        val s = session ?: return
        session = null
        release(s)
    }

    /** Ends and frees a session nothing uses any more. */
    fun release(s: Session) {
        thread(name = "inkbridge-disconnect") {
            runCatching { s.disconnect() }
            s.close() // free the native session
        }
    }
}
