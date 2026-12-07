package org.inkbridge.android

/**
 * The pad's keeper, at most one at a time: a keeper goes on while its [turn][start] is the
 * current one and not cancelled. [stop] cancels the current turn at once, so a keeper still
 * waiting on the network can't go on beside the next one when the pad shows again.
 *
 * Generic over the turn (the core's `Attempt` in the app) so it is testable without the core.
 */
class KeeperSlot<T : Any>(private val cancel: (T) -> Unit, private val isCancelled: (T) -> Boolean) {
    @Volatile private var current: T? = null

    /** A new keeper's turn made by [make], or null while a keeper runs. */
    fun start(make: () -> T): T? {
        if (current?.let(isCancelled) == false) return null
        return make().also { current = it }
    }

    /** Whether the keeper of [turn] goes on. */
    fun wanted(turn: T): Boolean = current === turn && !isCancelled(turn)

    /** Stops the running keeper, if any: it returns at once and no longer counts. */
    fun stop() {
        current?.let(cancel)
    }
}
