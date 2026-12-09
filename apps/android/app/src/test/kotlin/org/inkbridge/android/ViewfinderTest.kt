package org.inkbridge.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewfinderTest {
    @Test
    fun theFrameIsASquareInTheMiddleOnEitherOrientation() {
        for ((width, height) in listOf(2560f to 1600f, 1600f to 2560f)) {
            val frame = Viewfinder.frame(width, height)
            assertEquals(1600f * Viewfinder.SIDE, frame.side, 0.01f)
            assertEquals(width / 2, frame.left + frame.side / 2, 0.01f)
            // Raised a little above the centre, inside the view, with room below for the hint.
            assertTrue(frame.top > 0 && frame.top + frame.side / 2 < height / 2)
            assertTrue(height - (frame.top + frame.side) > frame.side * 0.2f)
        }
    }
}
