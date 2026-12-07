package org.inkbridge.android

/** `inkbridge:pair?...` links, e.g. from the system camera's QR scanner or adb. */
object DeepLink {
    /**
     * The pairing code an intent's [data] carries, if it is new: not when the activity is
     * [recreated] (rotation, resize, restore) or [fromHistory] (reopened from Recents), where
     * the intent is the old one and was handled already.
     */
    fun pairingCode(data: String?, recreated: Boolean, fromHistory: Boolean): String? =
        data?.takeIf { it.startsWith("inkbridge:") && !recreated && !fromHistory }
}
