package org.inkbridge.android

import android.util.Log
import org.inkbridge.core.LogLevel
import org.junit.Assert.assertEquals
import org.junit.Test

class CoreLogTest {
    @Test
    fun eachLevelGoesToLogcatAtItsPriority() {
        assertEquals(
            listOf(Log.ERROR, Log.WARN, Log.INFO, Log.DEBUG),
            listOf(LogLevel.ERROR, LogLevel.WARN, LogLevel.INFO, LogLevel.DEBUG).map(CoreLog::priority)
        )
    }
}
