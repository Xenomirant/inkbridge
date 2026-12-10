package org.inkbridge.android

import android.view.MotionEvent
import org.inkbridge.core.PenContact
import org.junit.Assert.assertEquals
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

    @Test
    fun thePenLiftsAndLandsAlsoBesideAFinger() {
        // Alone, the pen goes down and up as the whole gesture.
        assertEquals(PenContact.CONTACT, StylusMapper.contact(MotionEvent.ACTION_DOWN, 0, 0))
        assertEquals(PenContact.CONTACT, StylusMapper.contact(MotionEvent.ACTION_MOVE, 0, 0))
        assertEquals(PenContact.HOVER, StylusMapper.contact(MotionEvent.ACTION_UP, 0, 0))
        assertEquals(PenContact.OUT_OF_RANGE, StylusMapper.contact(MotionEvent.ACTION_CANCEL, 0, 0))
        // Beside a finger (pointer 0), the pen (pointer 1) lands and lifts as a pointer.
        assertEquals(PenContact.CONTACT, StylusMapper.contact(MotionEvent.ACTION_POINTER_DOWN, 1, 1))
        assertEquals(PenContact.HOVER, StylusMapper.contact(MotionEvent.ACTION_POINTER_UP, 1, 1))
        // The finger coming or going: the pen stays down.
        assertEquals(PenContact.CONTACT, StylusMapper.contact(MotionEvent.ACTION_POINTER_DOWN, 0, 1))
        assertEquals(PenContact.CONTACT, StylusMapper.contact(MotionEvent.ACTION_POINTER_UP, 0, 1))
        assertEquals(null, StylusMapper.contact(MotionEvent.ACTION_HOVER_MOVE, 0, 0))
    }
}
