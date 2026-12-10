package org.inkbridge.android

import android.content.Context
import android.graphics.Color
import android.net.wifi.WifiManager
import android.os.Bundle
import android.os.SystemClock
import android.view.Gravity
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import kotlin.concurrent.thread
import org.inkbridge.core.Attempt

/** Full-screen writing pad bound to the live session. */
class PadActivity : ComponentActivity() {

    private lateinit var info: TextView

    /** Over the pad while the connection is lost: which computer, and Cancel. */
    private lateinit var reconnect: android.view.View
    private lateinit var reconnectText: TextView
    private lateinit var pad: PenPadView
    private var decoder: VideoDecoder? = null

    /**
     * The session this screen was built around. Its views and decoder use
     * it until they are gone, so it is freed in [onDestroy], not earlier.
     */
    private var own: org.inkbridge.core.Session? = null

    /**
     * Stops the Wi-Fi radio from sleeping between packets while the pad is
     * on screen. Without it the first frames after a pause arrive up to a
     * few hundred milliseconds late.
     */
    private val wifiLock by lazy {
        (applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "inkbridge:pad")
            .apply { setReferenceCounted(false) }
    }

    /** Types on the computer; its button shows when the computer can type. */
    private lateinit var keyboard: KeyboardBridge
    private var keysChip: TextView? = null
    private var extraKeys: android.view.View? = null

    /** One-finger touch; shown only when the computer takes real touch. */
    private var touchChip: TextView? = null

    /** Opens the display menu; shown only when the computer has several. */
    private var screens: TextView? = null

    /** The bars over the picture; they fade while the pen is drawing. */
    private var controls: List<android.view.View> = emptyList()
    private val showControls = Runnable { controls.forEach { it.animate().alpha(1f).setDuration(200).start() } }

    /** Gets the bars out of the way of the pen, and back when it rests. */
    private fun dimControls() {
        controls.forEach {
            it.animate().cancel()
            it.alpha = DIMMED
        }
        info.removeCallbacks(showControls)
        info.postDelayed(showControls, RESTORE_MS)
    }

    /** Shows or hides the tablet's keyboard together with the key row. */
    private fun setTyping(on: Boolean) {
        android.util.Log.d("Inkbridge", "keyboard ${if (on) "open" else "closed"}")
        if (on) keyboard.show() else keyboard.hide()
        extraKeys?.visibility = if (on) android.view.View.VISIBLE else android.view.View.GONE
        keysChip?.let { Ui.setChecked(it, on) }
        if (!on) hideSystemBars()
    }

    private fun dp(value: Float): Int = (value * resources.displayMetrics.density).toInt()

    /** The warning on show, so a repeated one (every tick) doesn't undim the controls while drawing. */
    private var shownWarning: String? = null

    /** Status text in the normal colour, or as a warning that brings the controls back once. */
    private fun status(text: String, warning: Boolean = false) {
        info.text = text
        info.setTextColor(if (warning) Ui.WARNING else Ui.TEXT)
        if (warning && text != shownWarning) {
            info.removeCallbacks(showControls)
            showControls.run()
        }
        shownWarning = if (warning) text else null
    }
    private var ticks = 0

    /** Whether the status shows every latency figure or only the total. */
    private var detailed = false
    private var lastFigures = ""
    private val ticker = object : Runnable {
        override fun run() {
            val s = SessionHolder.session
            if (s == null) {
                status("Disconnected", warning = true)
                return
            }
            when (val tick = PadReturn.tick(s.takenOverNotice(), s.isConnected(), SystemClock.elapsedRealtime())) {
                is PadTick.Leave -> {
                    leaveTakenOver(s, tick.notice)
                    return
                }

                PadTick.Reconnecting -> {
                    // The keeper reconnects.
                    status("Connection lost", warning = true)
                    reconnectText.text = HomeStatus.reconnecting(s.host().name)
                    reconnect.visibility = android.view.View.VISIBLE
                    info.postDelayed(this, 250)
                    return
                }

                PadTick.Running -> {}
            }
            reconnect.visibility = android.view.View.GONE
            val host = s.host()
            screens?.visibility = if (s.displays().size > 1) android.view.View.VISIBLE else android.view.View.GONE
            keysChip?.visibility = if (s.keyboardAvailable()) android.view.View.VISIBLE else android.view.View.GONE
            touchChip?.visibility = if (s.nativeTouch()) android.view.View.VISIBLE else android.view.View.GONE
            if (s.keyboardAvailable()) keyboard.applyNames(s.keyNames())
            pad.onHostRegion(host.regionX, host.regionY, host.regionWidth, host.regionHeight)
            val link = if (host.usb) "USB" else "Wi-Fi"
            val l = s.latency()
            val full = if (s.hasVideo()) {
                EncoderNote.status(
                    "%s · %s · screen %.0f ms (p95 %.0f) · encode %.0f · net %.0f · %.0f fps · %.1f Mbit/s".format(
                        host.name,
                        link,
                        l.totalMs,
                        l.totalP95Ms,
                        l.encodeMs,
                        l.networkMs,
                        l.fps,
                        l.bitrateMbps
                    ),
                    l.encoder
                )
            } else {
                "${host.name} · ${"%.1f".format(s.rttUs().toDouble() / 1000.0)} ms"
            }
            // On screen: the short form; tap it for every figure.
            val problem = decoder?.problem
            val line = when {
                detailed || !s.hasVideo() -> full
                else -> "%s · %s · %.0f ms".format(host.name, link, l.totalMs)
            }
            status(
                if (problem != null) "${host.name} · $problem" else PenElsewhere.status(line, s.penElsewhere()),
                warning = problem != null
            )
            lastFigures = full
            if (++ticks % 8 == 0) android.util.Log.d("Inkbridge", lastFigures.substringAfter(" · "))
            // Fast enough that the area follows a rotation almost at once.
            info.postDelayed(this, 250)
        }
    }

    /**
     * Another tablet took the computer over ([PadReturn.tick]): back to the home screen, which
     * shows the core's [notice] ("iPad is using Desk PC now."). Getting it back is the user's
     * tap on the computer (it takes over in turn): the keeper stops with the session and doesn't
     * fight for it.
     */
    private fun leaveTakenOver(session: org.inkbridge.core.Session, notice: Notice) {
        SessionHolder.notice = notice
        // Not at the next start either.
        Storage(this).openPad = null
        if (SessionHolder.session === session) SessionHolder.session = null
        // A dialog still open when the pad goes would leak its window.
        displayDialog?.dismiss()
        finish()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val session = SessionHolder.session ?: run {
            finish()
            return
        }
        own = session
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        // The whole screen is the pad: don't leave room for system bars or
        // a vendor's window caption (they are hidden, or drawn over it).
        WindowCompat.setDecorFitsSystemWindows(window, false)

        pad = PenPadView(this, session)
        val screen = if (session.hasVideo()) SurfaceView(this) else null
        val client = Core.client(this)
        val ink = if (screen != null) InkLayer(this, session, client.inkPreview()) else null
        pad.inkLayer = ink
        info = Ui.label(this, "", 12f, Ui.TEXT).apply { setPadding(dp(10f), dp(5f), dp(10f), dp(5f)) }
        val clear = Ui.chip(this, "Clear") { pad.clearInk() }
        val (inkChip, fingerChip) = switchChips(client, ink)
        // Zoomable view: "View" switches two-finger gestures to moving and
        // zooming the tablet's view of the desktop; "Fit" shows it all.
        val view = Ui.chip(this, "View") { chip ->
            pad.viewMode = !pad.viewMode
            Ui.setChecked(chip, pad.viewMode)
        }
        val fit = Ui.chip(this, "Fit") { pad.fitWholeDisplay() }
        // Which of the computer's displays to show and draw on.
        val choose = Ui.chip(this, "Screen") { chooseDisplay(session) }.apply {
            visibility = android.view.View.GONE
        }
        screens = choose
        keyboard = KeyboardBridge(this) { SessionHolder.session }
        val keys = keyboard.extraKeys(this) { setTyping(false) }.apply { visibility = android.view.View.GONE }
        extraKeys = keys
        val typing = Ui.chip(this, "Keys") { setTyping(!keyboard.shown) }
            .apply { visibility = android.view.View.GONE }
        keysChip = typing
        val tools = if (screen != null) {
            Ui.glassBar(this, inkChip, fingerChip, view, fit, choose, typing)
        } else {
            Ui.glassBar(this, clear, typing)
        }
        val status = Ui.glassBar(this, info)
        controls = listOf(tools, status)
        status.setOnClickListener { detailed = !detailed }
        pad.onPenDown = ::dimControls
        setContentView(padLayout(screen, ink, keys, tools, status))
        hideSystemBars()
        screen?.let { attachVideo(session, it) }

        onBackPressedDispatcher.addCallback(
            this,
            object : OnBackPressedCallback(true) {
                override fun handleOnBackPressed() = leave()
            }
        )
    }

    /** Back, or Cancel while reconnecting: home, and the keeper stops at once. */
    private fun leave() {
        // Left on purpose: don't reconnect at the next start, and don't let
        // the computer on the cable open the pad again until the user taps it.
        Storage(this).openPad = null
        Core.client(this).pauseCable()
        SessionHolder.session = null
        keeper.stop()
        finish()
    }

    /** The "Ink" and "Touch" switches, kept by the core's client. */
    private fun switchChips(client: org.inkbridge.core.Client, ink: InkLayer?): Pair<TextView, TextView> {
        // Local ink over the picture: the short grey trail behind the pen tip.
        val inkChip = Ui.chip(this, "Ink") { chip ->
            val on = !client.inkPreview()
            runCatching { client.setInkPreview(on) }
            ink?.setEnabled(on)
            Ui.setChecked(chip, on)
        }.apply { Ui.setChecked(this, client.inkPreview()) }
        // One-finger touch while no pen is near, where the computer takes
        // real touch (otherwise the ticker keeps the chip hidden).
        pad.fingerTouch = client.fingerTouch()
        val fingerChip = Ui.chip(this, "Touch") { chip ->
            runCatching { client.setFingerTouch(!client.fingerTouch()) }
            // What was saved: unchanged if saving failed.
            val on = client.fingerTouch()
            pad.fingerTouch = on
            Ui.setChecked(chip, on)
        }.apply {
            Ui.setChecked(this, client.fingerTouch())
            visibility = android.view.View.GONE
        }
        touchChip = fingerChip
        return inkChip to fingerChip
    }

    /** The pad under the picture and the ink, with the bars over them. */
    private fun padLayout(
        screen: SurfaceView?,
        ink: InkLayer?,
        keys: android.view.View,
        tools: android.view.View,
        status: android.view.View
    ): FrameLayout {
        val margin = dp(8f)
        return FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            // The keyboard closed another way (its own ⌄ button, Back):
            // put the key row away too.
            var imeWasVisible = false
            androidx.core.view.ViewCompat.setOnApplyWindowInsetsListener(this) { _, insets ->
                val imeVisible = insets.isVisible(WindowInsetsCompat.Type.ime())
                if (imeWasVisible && !imeVisible && keyboard.shown) setTyping(false)
                imeWasVisible = imeVisible
                insets
            }
            screen?.let { addView(it, FrameLayout.LayoutParams(0, 0)) }
            ink?.let { addView(it.view) }
            addView(pad)
            addView(keyboard, FrameLayout.LayoutParams(1, 1))
            addView(
                keys,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.CENTER_HORIZONTAL
                ).apply { setMargins(margin, margin * 6, margin, margin) }
            )
            addView(
                tools,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.START
                ).apply { setMargins(margin, margin, margin, margin) }
            )
            addView(
                status,
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.TOP or Gravity.END
                ).apply { setMargins(margin, margin, margin, margin) }
            )
            addView(
                reconnectPanel(),
                FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                    Gravity.CENTER
                )
            )
        }
    }

    /** Hidden until the connection is lost: "Reconnecting to …" and Cancel. */
    private fun reconnectPanel(): android.view.View {
        reconnectText = Ui.label(this, "", 16f, Ui.TEXT, bold = true)
        reconnect = Ui.glassBar(this, reconnectText, Ui.chip(this, "Cancel") { leave() }).apply {
            setPadding(dp(16f), dp(10f), dp(8f), dp(10f))
            visibility = android.view.View.GONE
        }
        return reconnect
    }

    /** A hardware keyboard types on the computer too; Back, volume and other system keys stay here. */
    override fun onKeyDown(keyCode: Int, event: android.view.KeyEvent): Boolean {
        val typesOnComputer = SessionHolder.session?.keyboardAvailable() == true
        if (!event.isSystem && typesOnComputer && keyboard.onKey(event)) return true
        return super.onKeyDown(keyCode, event)
    }

    /** The computer's screen, decoded under the transparent pen layer. */
    private fun attachVideo(session: org.inkbridge.core.Session, screen: SurfaceView) {
        pad.videoMode = true
        // Keep the picture exactly on the pen's active area.
        pad.onAreaChanged = { r ->
            screen.layoutParams = FrameLayout.LayoutParams(r.width().toInt(), r.height().toInt()).apply {
                leftMargin = r.left.toInt()
                topMargin = r.top.toInt()
            }
        }
        // View gesture preview: stretch and move the current picture so the
        // selected part of the desktop fills the area, until the computer
        // switches to capturing exactly that part.
        pad.onViewPreview = { draft ->
            val area = pad.activeArea()
            val shown = pad.shownRegion()
            if (draft.width() > 0f && shown.width() > 0f) {
                val s = area.width() / draft.width() // screen px per desktop px
                screen.layoutParams = FrameLayout.LayoutParams(
                    (shown.width() * s).toInt(),
                    (shown.height() * s).toInt()
                ).apply {
                    leftMargin = (area.left + (shown.left - draft.left) * s).toInt()
                    topMargin = (area.top + (shown.top - draft.top) * s).toInt()
                }
            }
        }
        screen.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                if (isFinishing) return // a stale pad (see onStart): its session is closed
                decoder = VideoDecoder(session, holder.surface).also { it.start() }
            }
            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
            override fun surfaceDestroyed(holder: SurfaceHolder) {
                decoder?.stop()
                decoder = null
            }
        })
    }

    private fun chooseDisplay(session: org.inkbridge.core.Session) {
        val displays = session.displays()
        if (displays.size < 2) return
        // An offer (to become an extra screen) has no size yet.
        val names = displays.map {
            if (it.width == 0u) it.name else "${it.name} · ${it.width}×${it.height}"
        }.toTypedArray()
        displayDialog = android.app.AlertDialog.Builder(this)
            .setTitle("Show which screen?")
            .setSingleChoiceItems(names, displays.indexOfFirst { it.current }) { dialog, which ->
                DisplayChoice.choose(
                    which,
                    shown = displays[which].current,
                    select = { runCatching { session.selectDisplay(it) } },
                    clearInk = { pad.clearInk() }
                )
                dialog.dismiss()
            }
            .setNegativeButton("Cancel", null)
            .setOnDismissListener {
                displayDialog = null
                hideSystemBars()
            }
            .show()
    }

    /** The open "Show which screen?" dialog, closed before the pad goes. */
    private var displayDialog: android.app.AlertDialog? = null

    /** The keeper's attempt: [leave] and [onStop] cancel it. */
    private val keeper = KeeperSlot<Attempt>(cancel = { it.cancel() }, isCancelled = { it.isCancelled() })

    /**
     * While the pad is on screen, the core keeps the session going: it
     * reconnects when the connection drops (the computer's app restarted,
     * Wi-Fi blinked) and moves a Wi-Fi session onto the USB cable when the
     * computer answers there. A new session rebuilds the pad.
     */
    private fun keepSession() {
        val current = SessionHolder.session ?: return
        val attempt = keeper.start(::Attempt) ?: return
        val metrics = resources.displayMetrics
        val client = Core.client(this)
        thread(name = "inkbridge-keeper") {
            val screen = VideoDecoder.screen(metrics.widthPixels, metrics.heightPixels)
            var better: org.inkbridge.core.Session? = null
            while (better == null && stillWanted(attempt, current)) {
                better = client.betterSession(current, screen, KEEPER_WAIT_MS, attempt)
            }
            val found = better
            runOnUiThread {
                if (found != null && stillWanted(attempt, current)) {
                    SessionHolder.session = found
                    recreate()
                } else {
                    found?.let(SessionHolder::release)
                }
                // This keeper is done: the next start makes a new one.
                attempt.cancel()
            }
        }
    }

    /** Whether the keeper of [attempt] goes on looking for a better session than [current]. */
    private fun stillWanted(attempt: Attempt, current: org.inkbridge.core.Session) =
        keeper.wanted(attempt) && SessionHolder.session === current

    override fun onDestroy() {
        displayDialog?.dismiss()
        super.onDestroy()
        decoder?.stop()
        decoder = null
        // Left by Back, or replaced after a reconnect.
        own?.let { if (SessionHolder.session !== it) SessionHolder.release(it) }
        own = null
    }

    override fun onStart() {
        super.onStart()
        // Its session ended or was replaced while this pad was hidden: don't show it again.
        if (PadReturn.isStale(own, SessionHolder.session)) {
            finish()
            return
        }
        runCatching { wifiLock.acquire() }
        info.post(ticker)
        keepSession()
    }

    override fun onStop() {
        super.onStop()
        runCatching { wifiLock.release() }
        info.removeCallbacks(ticker)
        // At once, so a reconnect under way doesn't go on in the background, nor beside the
        // next keeper when the pad shows again.
        keeper.stop()
    }

    private companion object {
        /** One round of the keeper: how long the core waits for a better link. */
        const val KEEPER_WAIT_MS = 1500u

        /** How see-through the bars are while the pen draws, and for how long after. */
        const val DIMMED = 0.15f
        const val RESTORE_MS = 1500L
    }

    private fun hideSystemBars() {
        WindowCompat.getInsetsController(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }
}
