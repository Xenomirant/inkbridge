package org.inkbridge.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PenElsewhereTest {
    private val ahead = InkLayer.Prediction(0f, 0f, 4f, 3f, 2f)
    private val line = "Studio · Wi-Fi · 34 ms"

    @Test
    fun theStatusSaysThePenIsOnAnotherTablet() {
        assertEquals("$line · pen on another tablet", PenElsewhere.status(line, true))
    }

    @Test
    fun theStatusIsUnchangedWhileThisTabletHasThePen() {
        assertEquals(line, PenElsewhere.status(line, false))
    }

    @Test
    fun noPredictionIsDrawnWhileThePenIsOnAnotherTablet() {
        assertNull(PenElsewhere.prediction(ahead, true))
    }

    @Test
    fun thePredictionIsDrawnAgainWhenThePenIsBack() {
        assertEquals(ahead, PenElsewhere.prediction(ahead, false))
        assertNull(PenElsewhere.prediction(null as InkLayer.Prediction?, false))
    }
}
