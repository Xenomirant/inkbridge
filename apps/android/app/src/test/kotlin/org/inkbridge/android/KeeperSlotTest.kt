package org.inkbridge.android

import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeeperSlotTest {
    private class Turn {
        var cancelled = false
    }

    private val slot = KeeperSlot<Turn>(cancel = { it.cancelled = true }, isCancelled = { it.cancelled })

    @Test
    fun oneKeeperRunsAtATime() {
        val first = slot.start(::Turn)!!
        assertTrue(slot.wanted(first))
        assertNull("a keeper runs", slot.start(::Turn))
    }

    /** The pad hid and showed again while the old keeper still waited on the network. */
    @Test
    fun stoppingEndsTheKeeperAtOnceAndANewOneTakesOver() {
        val old = slot.start(::Turn)!!
        slot.stop()
        assertTrue("the old keeper's wait returns", old.cancelled)
        assertFalse(slot.wanted(old))
        val new = slot.start(::Turn)!!
        assertTrue(slot.wanted(new))
        assertFalse("the old keeper stays stopped", slot.wanted(old))
    }

    @Test
    fun aKeeperThatEndedByItselfMakesRoomForTheNext() {
        val done = slot.start(::Turn)!!
        done.cancelled = true
        assertNotNull(slot.start(::Turn))
    }

    @Test
    fun stoppingWithoutAKeeperDoesNothing() {
        slot.stop()
        assertNotNull(slot.start(::Turn))
    }
}
