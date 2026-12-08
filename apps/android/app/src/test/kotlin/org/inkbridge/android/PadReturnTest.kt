package org.inkbridge.android

import org.inkbridge.core.InkbridgeException
import org.junit.Assert.assertEquals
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

    @Test
    fun aTakenOverPadLeavesWithTheCoresNoticeForAFewMinutes() {
        val tick = PadReturn.tick("iPad is using Desk PC now.", connected = false, nowMs = 500)
        assertEquals(PadTick.Leave(Notice("iPad is using Desk PC now.", 500 + Notice.TAKEN_OVER_MS)), tick)
    }

    @Test
    fun aDroppedPadWaitsForTheKeeperAndALivePadRuns() {
        assertEquals(PadTick.Reconnecting, PadReturn.tick(null, connected = false, nowMs = 0))
        assertEquals(PadTick.Running, PadReturn.tick(null, connected = true, nowMs = 0))
    }

    @Test
    fun aPadBroughtBackWhileAnotherTabletDrawsIsGivenUp() {
        assertTrue(PadReturn.forgetAfterFailedRestore(InkbridgeException.Busy("In use by iPad.")))
        assertFalse(PadReturn.forgetAfterFailedRestore(InkbridgeException.Unreachable("Couldn't reach the computer.")))
        assertFalse(PadReturn.forgetAfterFailedRestore(IllegalStateException("boom")))
    }

    @Test
    fun aPadBroughtBackIsForgottenWhenTheUserCancelsIt() {
        assertTrue(PadReturn.forgetAfterCancelledRestore(tapped = false))
        assertFalse(PadReturn.forgetAfterCancelledRestore(tapped = true))
    }
}
