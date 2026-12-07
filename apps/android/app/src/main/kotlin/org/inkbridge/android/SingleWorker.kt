package org.inkbridge.android

/**
 * At most one background worker that runs while it is wanted. A [start] that comes before
 * the running worker has noticed a [stop] keeps that worker going instead of adding a
 * second one (a quick pause and resume while it waits).
 */
class SingleWorker {
    private var running = false

    /** Whether the worker should go on, e.g. before it acts on what it found. */
    @get:Synchronized
    var wanted = false
        private set

    /** Wants the worker. True when none runs and the caller must start one. */
    @Synchronized
    fun start(): Boolean {
        wanted = true
        if (running) return false
        running = true
        return true
    }

    /** No longer wants the worker. It ends at its next [keepGoing]. */
    @Synchronized
    fun stop() {
        wanted = false
    }

    /**
     * Asked by the worker before each round. False means it must end now: it counts as
     * gone, and the next [start] asks for a new one.
     */
    @Synchronized
    fun keepGoing(): Boolean {
        if (!wanted) running = false
        return wanted
    }
}
