package org.inkbridge.android

import android.view.MotionEvent
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class StylusMapperTest {
    @Test
    fun everyPenButtonCountsAsTheBarrelButton() {
        assertTrue(StylusMapper.isBarrelPressed(MotionEvent.BUTTON_STYLUS_PRIMARY))
        assertTrue(StylusMapper.isBarrelPressed(MotionEvent.BUTTON_STYLUS_SECONDARY))
        assertTrue(StylusMapper.isBarrelPressed(MotionEvent.BUTTON_SECONDARY))
        assertFalse(StylusMapper.isBarrelPressed(0))
        assertFalse(StylusMapper.isBarrelPressed(MotionEvent.BUTTON_PRIMARY))
    }
}
