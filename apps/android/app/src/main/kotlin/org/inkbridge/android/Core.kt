package org.inkbridge.android

import android.content.Context
import org.inkbridge.core.Client

/**
 * The app's one [Client] (the core: identity, paired computers,
 * connecting by any link). Its data lives in the app's private files.
 */
object Core {
    @Volatile private var client: Client? = null

    fun client(context: Context): Client = client ?: synchronized(this) {
        client ?: run {
            CoreLog.start(context)
            Client(java.io.File(context.applicationContext.filesDir, "core").path, deviceName())
        }.also {
            Storage(context).moveToCore(it)
            client = it
        }
    }
}
