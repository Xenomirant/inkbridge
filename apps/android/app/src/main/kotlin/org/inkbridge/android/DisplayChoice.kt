package org.inkbridge.android

/**
 * Choosing an entry of the display menu, free of Android types for unit tests.
 */
object DisplayChoice {
    /**
     * Asks the computer to show entry [which] ([select]), also when it is the display already
     * [shown]: the computer then restarts its picture, which recovers a picture whose capture
     * failed. The ink is cleared ([clearInk]) only for another display.
     */
    fun choose(which: Int, shown: Boolean, select: (UInt) -> Unit, clearInk: () -> Unit) {
        if (!shown) clearInk()
        select(which.toUInt())
    }
}
