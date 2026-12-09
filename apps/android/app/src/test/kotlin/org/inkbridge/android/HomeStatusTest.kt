package org.inkbridge.android

import org.inkbridge.core.InkbridgeException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class HomeStatusTest {
    @Test
    fun aNoticeStaysUntilTheNextConnection() {
        val failed = Notice("In use by Pad.")
        assertEquals("In use by Pad.", HomeStatus.idle(failed, nowMs = Long.MAX_VALUE - 1, hasHosts = true))
        assertNull(HomeStatus.changesIn(failed, nowMs = 0))
        assertEquals("", HomeStatus.idle(null, nowMs = 0, hasHosts = true))
        assertEquals(
            "Start Inkbridge on your computer to get its QR code.",
            HomeStatus.idle(null, nowMs = 0, hasHosts = false)
        )
    }

    @Test
    fun aTakeOverNoticeExpiresAfterAFewMinutes() {
        val notice = Notice.takenOver("iPad is using Desk PC now.", nowMs = 1_000)
        assertEquals("iPad is using Desk PC now.", HomeStatus.idle(notice, nowMs = 1_000, hasHosts = true))
        assertEquals(Notice.TAKEN_OVER_MS, HomeStatus.changesIn(notice, nowMs = 1_000))
        assertEquals(1L, HomeStatus.changesIn(notice, nowMs = Notice.TAKEN_OVER_MS + 999))
        val later = Notice.TAKEN_OVER_MS + 1_000
        assertEquals("", HomeStatus.idle(notice, nowMs = later, hasHosts = true))
        assertNull(HomeStatus.changesIn(notice, nowMs = later))
    }

    @Test
    fun theCoresErrorsShowAsTheCoreWroteThem() {
        assertEquals("In use by Pad.", HomeStatus.failure(InkbridgeException.Busy("In use by Pad.")))
        val unreachable = "Couldn't reach the computer at 192.168.1.5. Connect the tablet to the same network."
        assertEquals(unreachable, HomeStatus.failure(InkbridgeException.Unreachable(unreachable)))
        assertEquals("Connection failed.", HomeStatus.failure(InkbridgeException.Transport("")))
    }

    @Test
    fun theTabletCodeSaysWhereToTypeIt() {
        val text = HomeStatus.tabletCode("K7Q4-MZP2")
        assertTrue(text, text.contains("\n\nK7Q4-MZP2\n\n"))
        assertTrue(text, text.contains("inkbridge-host --tablet-code K7Q4-MZP2"))
    }

    @Test
    fun connectingAndReconnectingNameTheComputer() {
        assertEquals("Connecting to Desk PC…", HomeStatus.connecting("Desk PC", pair = false))
        assertEquals("Pairing with 192.168.1.5…", HomeStatus.connecting("192.168.1.5", pair = true))
        assertEquals("Connection lost. Reconnecting to Desk PC…", HomeStatus.reconnecting("Desk PC"))
    }

    @Test
    fun otherFailuresSayTheConnectionFailed() {
        assertEquals("Connection failed: boom", HomeStatus.failure(IllegalStateException("boom")))
    }

    @Test
    fun aPadLeftOnPurposeSaysTheCableWaitsForATap() {
        assertEquals(HomeStatus.CABLE_PAUSED, HomeStatus.idle(null, nowMs = 0, hasHosts = true, cablePaused = true))
        // A notice (say, a take-over) still comes first, and no computers is said first of all.
        val notice = Notice("iPad is using Desk PC now.")
        assertEquals(notice.text, HomeStatus.idle(notice, nowMs = 0, hasHosts = true, cablePaused = true))
        assertEquals(
            "Start Inkbridge on your computer to get its QR code.",
            HomeStatus.idle(null, nowMs = 0, hasHosts = false, cablePaused = true)
        )
    }
}
