package org.inkbridge.android

/**
 * Which latency keys go into the H.264 decoder's format. Decoders usually ignore keys they
 * don't know, but some refuse one and fail to start (a Samsung Exynos decoder refuses
 * `KEY_OPERATING_RATE` with NO_MEMORY), so plainer variants follow the tuned one.
 */
data class DecoderVariant(
    val label: String,
    val lowLatency: Boolean,
    val operatingRate: Boolean,
    val vendorKeys: Boolean
) {
    companion object {
        val TUNED = DecoderVariant("latency-tuned", lowLatency = true, operatingRate = true, vendorKeys = true)

        /** The tuned variant, then one key less at a time, the one most likely to be refused first. */
        val ALL = listOf(
            TUNED,
            DecoderVariant("no-operating-rate", lowLatency = true, operatingRate = false, vendorKeys = true),
            DecoderVariant("no-vendor-keys", lowLatency = true, operatingRate = false, vendorKeys = false),
            DecoderVariant("plain", lowLatency = false, operatingRate = false, vendorKeys = false)
        )

        /** The variants to try, starting at the one that last started (all of them if none did). */
        fun startingAt(remembered: DecoderVariant?): List<DecoderVariant> =
            if (remembered in ALL) ALL.dropWhile { it != remembered } else ALL
    }
}

/**
 * Which variant each decoder (by name) starts from. A start that needed a plainer variant is
 * remembered only once it repeats: [confirmAfter] starts in a row on the same decoder with
 * the same plainer variant. One failure of the tuned format (say, a decoder from the last
 * surface not yet released) then costs that start only, and the latency-tuned format is tried
 * again next time. A start with the tuned format forgets the decoder's history.
 */
class VariantMemory(private val confirmAfter: Int = 2) {
    private class Streak(val variant: DecoderVariant, var times: Int)

    private val streaks = HashMap<String, Streak>()

    /** The variant to start [decoder] from, or null to start from the tuned one. */
    @Synchronized
    fun startFrom(decoder: String): DecoderVariant? = streaks[decoder]?.takeIf { it.times >= confirmAfter }?.variant

    /** Records that [decoder] started with [variant]. */
    @Synchronized
    fun started(decoder: String, variant: DecoderVariant) {
        val streak = streaks[decoder]
        when {
            variant == DecoderVariant.TUNED -> streaks.remove(decoder)
            streak?.variant == variant -> streak.times++
            else -> streaks[decoder] = Streak(variant, 1)
        }
    }
}

/** What [firstThatStarts] needs from a decoder: the `MediaCodec` adapter, or a fake in tests. */
interface VariantStarter<T> {
    /** A fresh instance for one attempt. If this fails, no variant can start: the error ends the search. */
    fun open(): T

    /** Configures and starts [candidate] for [variant]; throws if the decoder refuses. */
    fun start(candidate: T, variant: DecoderVariant)

    /** Lets go of an instance that did not start. */
    fun release(candidate: T)

    /** False once nobody wants a decoder any more (stopped, or the surface is gone). */
    fun keepTrying(): Boolean

    /** Whether the same variant may start if tried once more. */
    fun isTransient(error: Exception): Boolean = false

    /** Told about every failed attempt, e.g. to log it. */
    fun failed(variant: DecoderVariant, error: Exception) = Unit
}

/** The instance that started and the variant it started with. */
data class Started<T>(val value: T, val variant: DecoderVariant)

/**
 * Starts a fresh instance with each of [variants] in turn and returns the first that starts.
 * A transient failure is retried once with the same variant before moving on. Every instance
 * that fails is released once. When none starts, or [VariantStarter.keepTrying] says stop,
 * the last failure is thrown with the earlier ones attached as suppressed.
 */
fun <T> firstThatStarts(variants: List<DecoderVariant>, starter: VariantStarter<T>): Started<T> {
    val failures = ArrayList<Exception>()
    for (variant in variants) {
        var tries = 0
        do {
            if (!starter.keepTrying()) throw lastOf(failures)
            val candidate = starter.open()
            val error = startOrRelease(starter, candidate, variant) ?: return Started(candidate, variant)
            failures += error
            starter.failed(variant, error)
        } while (++tries < 2 && starter.isTransient(error))
    }
    throw lastOf(failures)
}

/** Starts [candidate]; returns why it failed, after releasing it, or null when it runs. */
@Suppress("TooGenericExceptionCaught") // any refusal moves on to the next variant
private fun <T> startOrRelease(starter: VariantStarter<T>, candidate: T, variant: DecoderVariant): Exception? {
    var started = false
    try {
        starter.start(candidate, variant)
        started = true
        return null
    } catch (e: Exception) {
        return e
    } finally {
        if (!started) starter.release(candidate)
    }
}

private fun lastOf(failures: List<Exception>): Exception {
    val last = failures.lastOrNull() ?: return IllegalStateException("stopped before a decoder started")
    failures.dropLast(1).filter { it !== last }.forEach(last::addSuppressed)
    return last
}

/**
 * Spaces out decoder starts after every variant failed, so the decoder is not rebuilt for
 * every keyframe: waits [firstMs], doubling up to [maxMs], until a start succeeds.
 * Times are in milliseconds on any monotonic clock.
 */
class StartBackoff(private val firstMs: Long = 500, private val maxMs: Long = 4000) {
    private var delayMs = 0L
    private var retryAt = 0L
    private var pending = false

    /** Records a failed start at [now]; returns how long to wait. */
    fun failed(now: Long): Long {
        delayMs = if (delayMs == 0L) firstMs else minOf(delayMs * 2, maxMs)
        retryAt = now + delayMs
        pending = true
        return delayMs
    }

    /** A start succeeded: the next failure waits [firstMs] again. */
    fun started() {
        delayMs = 0
        retryAt = 0
        pending = false
    }

    /** Whether starts are still on hold at [now]. */
    fun waiting(now: Long): Boolean = now < retryAt

    /** True once when the wait is over, the moment to ask for a keyframe and try again. */
    fun due(now: Long): Boolean {
        if (!pending || now < retryAt) return false
        pending = false
        return true
    }
}
