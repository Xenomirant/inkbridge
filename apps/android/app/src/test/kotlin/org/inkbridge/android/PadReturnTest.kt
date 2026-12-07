package org.inkbridge.android

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PadReturnTest {
    @Test
    fun theRootHomeScreenWithALiveSessionReopensThePad() {
        assertTrue(PadReturn.reopenFromHome(root = true, busy = false, hasSession = true))
    }

    @Test
    fun aBusyOrNonRootHomeScreenStays() {
        assertFalse(PadReturn.reopenFromHome(root = true, busy = true, hasSession = true))
        assertFalse(PadReturn.reopenFromHome(root = false, busy = false, hasSession = true))
    }

    @Test
    fun withoutASessionTheHomeScreenStays() {
        assertFalse(PadReturn.reopenFromHome(root = true, busy = false, hasSession = false))
    }

    @Test
    fun aPadWhoseSessionWasReplacedOrEndedIsStale() {
        val own = Any()
        assertFalse(PadReturn.isStale(own, own))
        assertTrue(PadReturn.isStale(own, Any()))
        assertTrue(PadReturn.isStale(own, null))
    }
}
