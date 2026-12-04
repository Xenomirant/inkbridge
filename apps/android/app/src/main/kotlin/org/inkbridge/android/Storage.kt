package org.inkbridge.android

import android.content.Context
import android.util.Base64
import org.inkbridge.core.Client
import org.inkbridge.core.DeviceIdentity
import org.inkbridge.core.parsePairingCode

/**
 * The app's own settings (drawing hand, the pad to reopen) in private app
 * storage. The identity and paired computers live in the core ([Core]).
 */
class Storage(context: Context) {
    private val prefs = context.getSharedPreferences("inkbridge", Context.MODE_PRIVATE)

    /**
     * Versions before the core kept the data stored the identity and paired
     * computers here: hand them to the core once, so computers still know
     * this tablet.
     */
    fun moveToCore(client: Client) {
        if (prefs.getBoolean(KEY_MOVED, false)) return
        val cert = prefs.getString(KEY_CERT, null)
        val key = prefs.getString(KEY_KEY, null)
        if (cert != null && key != null) {
            runCatching { client.importIdentity(DeviceIdentity(decode(cert), decode(key))) }
        }
        val hosts = prefs.getString(KEY_HOSTS, null)?.let(PairedHosts::decode)
            // The oldest versions kept a single pairing.
            ?: prefs.getString(KEY_CODE, null)?.let {
                listOf(
                    PairedHost(
                        it,
                        prefs.getString(KEY_NAME, null) ?: "computer",
                        "",
                        System.currentTimeMillis()
                    )
                )
            }
            ?: emptyList()
        hosts.forEach { h -> runCatching { client.importHost(h.code, h.name, h.lastUsedMs.toULong()) } }
        prefs.edit().putBoolean(KEY_MOVED, true).apply()
    }

    /** Forgets [fingerprint]'s open pad too. */
    fun forgetOpenPad(fingerprint: String) {
        val open = openPad
        if (open != null && runCatching { parsePairingCode(open).hostFingerprint }.getOrNull() == fingerprint) {
            openPad = null
        }
    }

    /**
     * The pairing code of the computer whose pad is open, while it is: set
     * when the pad opens, cleared when the user leaves it. If Android stops
     * the app meanwhile (an update, low memory), the next start reconnects.
     */
    var openPad: String?
        get() = prefs.getString(KEY_OPEN_PAD, null)
        set(value) = prefs.edit().putString(KEY_OPEN_PAD, value).apply()

    /** The hand the user draws with; null until they've been asked. */
    var hand: Hand?
        get() = prefs.getString(KEY_HAND, null)?.let { v -> Hand.entries.firstOrNull { it.name == v } }
        set(value) = prefs.edit().putString(KEY_HAND, value?.name).apply()

    private fun decode(s: String) = Base64.decode(s, Base64.NO_WRAP)

    private companion object {
        const val KEY_CERT = "identity.cert"
        const val KEY_KEY = "identity.key"
        const val KEY_CODE = "paired.code"
        const val KEY_NAME = "paired.name"
        const val KEY_OPEN_PAD = "open_pad"
        const val KEY_HAND = "hand"
        const val KEY_HOSTS = "paired.hosts"
        const val KEY_MOVED = "moved_to_core"
    }
}
