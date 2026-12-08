package org.inkbridge.android

/**
 * Choosing an entry of the display menu. Pure, so it is tested.
 */
object DisplayChoice {
    /**
     * Asks the computer to show entry [which] ([select]), also when it is the display already
     * [shown]: the computer then starts its picture again, which brings back a picture that stopped
     * (its capture failed). The ink is cleared ([clearInk]) only for another display.
     */
    fun choose(which: Int, shown: Boolean, select: (UInt) -> Unit, clearInk: () -> Unit) {
        if (!shown) clearInk()
        select(which.toUInt())
    }
}
