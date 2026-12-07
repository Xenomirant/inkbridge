package org.inkbridge.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class DeepLinkTest {
    private val link = "inkbridge:pair?v=1"

    @Test
    fun aNewPairingLinkIsHandled() {
        assertEquals(link, DeepLink.pairingCode(link, recreated = false, fromHistory = false))
    }

    @Test
    fun aRecreatedScreenDoesNotPairAgain() {
        assertNull(DeepLink.pairingCode(link, recreated = true, fromHistory = false))
    }

    @Test
    fun reopeningFromRecentsDoesNotPairAgain() {
        assertNull(DeepLink.pairingCode(link, recreated = false, fromHistory = true))
    }

    @Test
    fun otherLaunchesCarryNoCode() {
        assertNull(DeepLink.pairingCode(null, recreated = false, fromHistory = false))
        assertNull(DeepLink.pairingCode("https://example.org", recreated = false, fromHistory = false))
    }
}
