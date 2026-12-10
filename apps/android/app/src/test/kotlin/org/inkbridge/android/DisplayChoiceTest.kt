package org.inkbridge.android

import org.junit.Assert.assertEquals
import org.junit.Test

class DisplayChoiceTest {
    private val events = mutableListOf<String>()

    private fun choose(which: Int, shown: Boolean) =
        DisplayChoice.choose(which, shown, select = { events += "select $it" }, clearInk = { events += "clear" })

    @Test
    fun anotherDisplayClearsTheInkAndIsSent() {
        choose(1, shown = false)
        assertEquals(listOf("clear", "select 1"), events)
    }

    @Test
    fun theShownDisplayIsSentAgainAndKeepsTheInk() {
        choose(0, shown = true)
        assertEquals(listOf("select 0"), events)
    }
}
