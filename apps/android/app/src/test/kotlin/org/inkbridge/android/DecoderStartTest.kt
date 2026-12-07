package org.inkbridge.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class DecoderStartTest {
    private class Transient : IllegalStateException("transient")

    /** Instances are numbers 0, 1, 2…; [refuse] says which start fails and how. */
    private class FakeStarter(private val refuse: (DecoderVariant, Int) -> Exception?) : VariantStarter<Int> {
        val tried = ArrayList<String>()
        val released = ArrayList<Int>()
        val failed = ArrayList<Exception>()
        var opened = 0
        var stopAfterTries = Int.MAX_VALUE

        override fun open(): Int = opened++
        override fun start(candidate: Int, variant: DecoderVariant) {
            tried += variant.label
            refuse(variant, candidate)?.let { throw it }
        }
        override fun release(candidate: Int) {
            released += candidate
        }
        override fun keepTrying(): Boolean = tried.size < stopAfterTries
        override fun isTransient(error: Exception): Boolean = error is Transient
        override fun failed(variant: DecoderVariant, error: Exception) {
            failed += error
        }
    }

    private val labels = DecoderVariant.ALL.map { it.label }

    @Test
    fun variantsDropOneKeyAtATimeOperatingRateFirst() {
        assertEquals(listOf("latency-tuned", "no-operating-rate", "no-vendor-keys", "plain"), labels)
        val tuned = DecoderVariant.ALL[0]
        val noRate = DecoderVariant.ALL[1]
        val noVendor = DecoderVariant.ALL[2]
        val plain = DecoderVariant.ALL[3]
        assertEquals(DecoderVariant.TUNED, tuned)
        assertTrue(tuned.lowLatency && tuned.operatingRate && tuned.vendorKeys)
        assertTrue(noRate.lowLatency && !noRate.operatingRate && noRate.vendorKeys)
        assertTrue(noVendor.lowLatency && !noVendor.operatingRate && !noVendor.vendorKeys)
        assertFalse(plain.lowLatency || plain.operatingRate || plain.vendorKeys)
    }

    @Test
    fun aRememberedVariantIsTriedFirstAndOnlyPlainerOnesFollow() {
        assertEquals(DecoderVariant.ALL, DecoderVariant.startingAt(null))
        assertEquals(
            listOf("no-vendor-keys", "plain"),
            DecoderVariant.startingAt(DecoderVariant.ALL[2]).map {
                it.label
            }
        )
        val unknown = DecoderVariant("other", lowLatency = true, operatingRate = true, vendorKeys = false)
        assertEquals(DecoderVariant.ALL, DecoderVariant.startingAt(unknown))
    }

    @Test
    fun aOneOffDowngradeIsNotRemembered() {
        val memory = VariantMemory()
        val noRate = DecoderVariant.ALL[1]
        memory.started("hw", noRate)
        assertNull(memory.startFrom("hw"))
        memory.started("hw", DecoderVariant.TUNED)
        memory.started("hw", noRate)
        assertNull(memory.startFrom("hw")) // not in a row: the tuned start in between
    }

    @Test
    fun aDowngradeThatRepeatsIsRememberedPerDecoder() {
        val memory = VariantMemory()
        val noRate = DecoderVariant.ALL[1]
        repeat(2) { memory.started("hw", noRate) }
        assertEquals(noRate, memory.startFrom("hw"))
        assertNull(memory.startFrom("other"))
        memory.started("hw", DecoderVariant.ALL[3]) // a different plainer variant starts a new streak
        assertNull(memory.startFrom("hw"))
        repeat(2) { memory.started("hw", noRate) }
        memory.started("hw", DecoderVariant.TUNED)
        assertNull(memory.startFrom("hw"))
    }

    @Test
    fun theTunedVariantStartsFirstWhenAccepted() {
        val fake = FakeStarter { _, _ -> null }
        val started = firstThatStarts(DecoderVariant.ALL, fake)
        assertEquals(Started(0, DecoderVariant.TUNED), started)
        assertEquals(listOf("latency-tuned"), fake.tried)
        assertTrue(fake.released.isEmpty())
    }

    @Test
    fun variantsAreTriedInOrderAndTheFirstThatStartsIsKept() {
        val fake = FakeStarter { v, _ ->
            if (v.operatingRate || v.vendorKeys) IllegalStateException(v.label) else null
        }
        val started = firstThatStarts(DecoderVariant.ALL, fake)
        assertEquals("no-vendor-keys", started.variant.label)
        assertEquals(2, started.value)
        assertEquals(labels.take(3), fake.tried)
        assertEquals(listOf(0, 1), fake.released) // each failure once, the started one never
        assertEquals(2, fake.failed.size)
    }

    @Test
    fun whenNoneStartsTheLastFailureIsThrownWithTheEarlierOnesSuppressed() {
        val errors = DecoderVariant.ALL.associateWith { IllegalArgumentException(it.label) }
        val fake = FakeStarter { v, _ -> errors.getValue(v) }
        val thrown = assertThrows(IllegalArgumentException::class.java) { firstThatStarts(DecoderVariant.ALL, fake) }
        assertSame(errors.getValue(DecoderVariant.ALL.last()), thrown)
        assertEquals(labels.dropLast(1), thrown.suppressed.map { it.message })
        assertEquals(labels, fake.tried)
        assertEquals(listOf(0, 1, 2, 3), fake.released)
    }

    @Test
    fun aTransientFailureIsRetriedOnceWithTheSameVariant() {
        val fake = FakeStarter { v, n -> if (v == DecoderVariant.TUNED && n == 0) Transient() else null }
        val started = firstThatStarts(DecoderVariant.ALL, fake)
        assertEquals(Started(1, DecoderVariant.TUNED), started)
        assertEquals(listOf("latency-tuned", "latency-tuned"), fake.tried)
        assertEquals(listOf(0), fake.released)
    }

    @Test
    fun aTransientFailureThatRepeatsMovesOn() {
        val fake = FakeStarter { v, _ -> if (v == DecoderVariant.TUNED) Transient() else null }
        val started = firstThatStarts(DecoderVariant.ALL, fake)
        assertEquals("no-operating-rate", started.variant.label)
        assertEquals(listOf("latency-tuned", "latency-tuned", "no-operating-rate"), fake.tried)
        assertEquals(listOf(0, 1), fake.released)
    }

    @Test
    fun aStopRequestEndsTheSearchAtOnce() {
        val first = IllegalStateException("surface gone")
        val fake = FakeStarter { _, n -> if (n == 0) first else null }
        fake.stopAfterTries = 1
        val thrown = assertThrows(IllegalStateException::class.java) { firstThatStarts(DecoderVariant.ALL, fake) }
        assertSame(first, thrown)
        assertEquals(listOf("latency-tuned"), fake.tried)
        assertEquals(listOf(0), fake.released)
    }

    @Test
    fun stoppedBeforeTheFirstAttemptOpensNothing() {
        val fake = FakeStarter { _, _ -> null }
        fake.stopAfterTries = 0
        assertThrows(IllegalStateException::class.java) { firstThatStarts(DecoderVariant.ALL, fake) }
        assertEquals(0, fake.opened)
    }

    @Test
    fun startsWaitLongerAfterEachFailureUpToTheLimit() {
        val b = StartBackoff(firstMs = 500, maxMs = 4000)
        assertFalse(b.waiting(0))
        assertFalse(b.due(0))
        assertEquals(listOf(500L, 1000L, 2000L, 4000L, 4000L), List(5) { b.failed(0) })
        b.started()
        assertEquals(500L, b.failed(1000))
    }

    @Test
    fun theEndOfAWaitIsDueOnce() {
        val b = StartBackoff(firstMs = 500, maxMs = 4000)
        b.failed(1000)
        assertTrue(b.waiting(1499))
        assertFalse(b.due(1499))
        assertFalse(b.waiting(1500))
        assertTrue(b.due(1500))
        assertFalse(b.due(1600))
    }
}
