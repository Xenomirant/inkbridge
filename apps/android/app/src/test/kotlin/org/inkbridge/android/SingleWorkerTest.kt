package org.inkbridge.android

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SingleWorkerTest {
    @Test
    fun onlyTheFirstStartMakesAWorker() {
        val w = SingleWorker()
        assertTrue(w.start())
        assertFalse(w.start())
        assertTrue(w.keepGoing())
    }

    @Test
    fun aRestartBeforeTheWorkerNoticedTheStopKeepsTheSameWorker() {
        val w = SingleWorker()
        assertTrue(w.start())
        w.stop()
        assertFalse(w.wanted)
        assertFalse(w.start())
        assertTrue(w.keepGoing())
    }

    @Test
    fun aStoppedWorkerEndsAndTheNextStartMakesANewOne() {
        val w = SingleWorker()
        assertTrue(w.start())
        w.stop()
        assertFalse(w.keepGoing())
        assertTrue(w.start())
        assertTrue(w.wanted)
    }
}
