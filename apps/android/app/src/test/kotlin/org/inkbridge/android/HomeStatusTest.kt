package org.inkbridge.android

import org.inkbridge.core.InkbridgeException
import org.junit.Assert.assertEquals
import org.junit.Test

class HomeStatusTest {
    @Test
    fun aNoticeStaysUntilTheNextConnection() {
        assertEquals("In use by Pad.", HomeStatus.idle("In use by Pad.", hasHosts = true))
        assertEquals("", HomeStatus.idle(null, hasHosts = true))
        assertEquals("Start Inkbridge on your computer to get its QR code.", HomeStatus.idle(null, hasHosts = false))
    }

    @Test
    fun theCoresErrorsShowAsTheCoreWroteThem() {
        assertEquals("In use by Pad.", HomeStatus.failure(InkbridgeException.Busy("In use by Pad.")))
        val unreachable = "Couldn't reach the computer at 192.168.1.5. Connect the tablet to the same network."
        assertEquals(unreachable, HomeStatus.failure(InkbridgeException.Unreachable(unreachable)))
        assertEquals("Connection failed.", HomeStatus.failure(InkbridgeException.Transport("")))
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
    fun aTakeOverSaysWhoUsesTheComputerNow() {
        assertEquals("iPad is using Desk PC now.", HomeStatus.takenOver("Taken over by iPad.", "Desk PC"))
        assertEquals(
            "Lenovo TB331FC is using Desk PC now.",
            HomeStatus.takenOver("Taken over by Lenovo TB331FC.", "Desk PC")
        )
    }

    @Test
    fun anEndReasonThatReadsOtherwiseShowsAsItIs() {
        assertEquals("The computer closed the session.", HomeStatus.takenOver("The computer closed the session.", "PC"))
        assertEquals("Taken over by .", HomeStatus.takenOver("Taken over by .", "PC"))
    }
}
