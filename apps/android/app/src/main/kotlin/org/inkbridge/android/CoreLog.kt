package org.inkbridge.android

import android.content.Context
import android.content.pm.ApplicationInfo
import android.util.Log
import org.inkbridge.core.LogLevel
import org.inkbridge.core.LogSink
import org.inkbridge.core.setLogSink

/**
 * The core's log lines in logcat, tagged "InkbridgeCore" (ADR-0019): why a
 * connection failed, on the tablet's side.
 */
class CoreLog : LogSink {
    override fun log(level: LogLevel, target: String, message: String) {
        Log.println(priority(level), TAG, "$target: $message")
    }

    companion object {
        const val TAG = "InkbridgeCore"

        /** Once, before the core is used: debug lines too in a debug build. */
        fun start(context: Context) {
            val debuggable = context.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
            setLogSink(CoreLog(), if (debuggable) LogLevel.DEBUG else LogLevel.INFO)
        }

        fun priority(level: LogLevel): Int = when (level) {
            LogLevel.ERROR -> Log.ERROR
            LogLevel.WARN -> Log.WARN
            LogLevel.INFO -> Log.INFO
            LogLevel.DEBUG -> Log.DEBUG
        }
    }
}
