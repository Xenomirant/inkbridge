package org.inkbridge.android

import org.junit.Assert.assertEquals
import org.junit.Test

class EncoderNoteTest {
    private val line = "Studio · Wi-Fi · 34 ms"

    @Test
    fun theDetailedStatusNamesAnEncoderTheCoreNames() {
        assertEquals("$line · software encoder", EncoderNote.status(line, "software encoder", detailed = true))
        assertEquals("$line · encoder: Enc B", EncoderNote.status(line, "encoder: Enc B", detailed = true))
    }

    @Test
    fun theShortStatusNeverNamesTheEncoder() {
        assertEquals(line, EncoderNote.status(line, "software encoder", detailed = false))
    }

    @Test
    fun theStatusIsUnchangedOnTheUsualEncoder() {
        assertEquals(line, EncoderNote.status(line, null, detailed = true))
        assertEquals(line, EncoderNote.status(line, " ", detailed = true))
    }
}
