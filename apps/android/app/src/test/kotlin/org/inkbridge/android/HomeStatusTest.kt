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
    fun otherFailuresSayTheConnectionFailed() {
        assertEquals("Connection failed: boom", HomeStatus.failure(IllegalStateException("boom")))
    }
}
