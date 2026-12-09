package org.inkbridge.android

import android.app.AlertDialog
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.view.Gravity
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import kotlin.concurrent.thread
import org.inkbridge.core.Attempt
import org.inkbridge.core.Session
import org.inkbridge.core.coreVersion
import org.inkbridge.core.parsePairingCode

/** Home screen: pair by QR code, reconnect to a paired computer. */
class MainActivity : ComponentActivity() {

    private lateinit var storage: Storage
    private lateinit var status: TextView
    private lateinit var cancel: TextView
    private lateinit var hostList: LinearLayout
    private lateinit var handLabel: TextView

    @Volatile private var busy = false

    /** The connection being made (UI thread only): Cancel stops it. */
    private var attempt: Attempt? = null

    /** Whether the user asked for [attempt] (not the app bringing back a pad after a restart). */
    private var attemptTapped = true

    private val scan = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        r.data?.getStringExtra(ScanActivity.EXTRA_CODE)?.let { pair(it) }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        storage = Storage(this)
        storage.hand?.let { StylusMapper.direction.hand = it }
        setContentView(buildUi())
        refresh()
        handleIntent(intent, recreated = savedInstanceState != null)
        if (storage.hand == null) askHand()
        // Android stopped the app while a pad was open (an update, low
        // memory): carry on where the user was, unless another tablet took
        // the computer meanwhile. That is the app's doing, not the user's,
        // so it doesn't take the computer back.
        if (savedInstanceState == null && SessionHolder.session == null) {
            storage.openPad?.let { code ->
                val name = Core.client(this).pairedHosts().firstOrNull { it.code == code }?.name ?: "computer"
                connect(code, pair = false, label = name, tapped = false)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleIntent(intent)
    }

    override fun onResume() {
        super.onResume()
        // A live session whose pad is gone (nothing above this screen in the task): show it
        // again rather than leave it running unseen.
        if (PadReturn.reopenFromHome(isTaskRoot, busy, SessionHolder.session != null)) {
            startActivity(Intent(this, PadActivity::class.java))
            return
        }
        refresh()
        startUsbWatcher()
    }

    override fun onPause() {
        super.onPause()
        usbWatcher.stop()
        status.removeCallbacks(noticeExpired) // onResume shows the line again
    }

    /** One USB watcher thread at most, also over a quick pause and resume while it waits. */
    private val usbWatcher = SingleWorker()

    /**
     * USB: while this screen is open, wait for a paired computer to dial in
     * over the tethering link (it dials the tablet: no firewall setup on the
     * computer). Connects without a tap as soon as the cable link is up.
     * The listener accepts one computer at a time, so it takes turns
     * between the paired ones.
     */
    private fun startUsbWatcher() {
        val client = Core.client(this)
        if (client.pairedHosts().isEmpty()) return
        if (!usbWatcher.start()) return
        val metrics = resources.displayMetrics
        val screen = VideoDecoder.screen(metrics.widthPixels, metrics.heightPixels)
        thread(name = "inkbridge-usb") {
            while (usbWatcher.keepGoing()) {
                // The core listens on the tethering link while one is up. A
                // connection started on this screen tries the cable itself.
                val session = if (busy) {
                    Thread.sleep(BUSY_POLL_MS)
                    null
                } else {
                    client.waitUsb(screen, USB_WAIT_MS)
                }
                when {
                    session == null -> {}

                    usbWatcher.wanted && !busy -> {
                        usbWatcher.stop()
                        runOnUiThread { onConnected(session) }
                    }

                    // Keep watching: the connection started here may fail.
                    else -> SessionHolder.release(session)
                }
            }
        }
    }

    /** Pairs with the computer of a pairing link this screen was opened with ([DeepLink]). */
    private fun handleIntent(intent: Intent, recreated: Boolean = false) {
        val fromHistory = (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0
        DeepLink.pairingCode(intent.data?.toString(), recreated, fromHistory)?.let { pair(it) }
    }

    private fun buildUi(): android.view.View {
        val pad = with(Ui) { dp(24f) }
        val column = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, pad * 2, pad, pad)
            addView(Ui.label(context, "Inkbridge", 34f, bold = true))
            addView(
                Ui.label(context, "Draw on your computer with this tablet's pen.", 16f, Ui.MUTED).apply {
                    setPadding(0, pad / 4, 0, pad)
                }
            )
            status = Ui.label(context, "", 15f, Ui.ACCENT).apply { setPadding(0, 0, 0, pad / 2) }
            addView(status)
            // While connecting: stops the attempt.
            cancel = Ui.chip(context, "Cancel") { cancelConnecting() }.apply {
                visibility = android.view.View.GONE
            }
            addView(
                cancel,
                LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = pad / 2 }
            )
            hostList = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
            addView(hostList)
            addView(
                Ui.primaryButton(context, "Pair with a computer") {
                    scan.launch(Intent(this@MainActivity, ScanActivity::class.java))
                },
                LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { topMargin = pad / 2 }
            )
            addView(
                Ui.label(context, "Scan the QR code that Inkbridge shows on the computer.", 13f, Ui.MUTED).apply {
                    gravity = Gravity.CENTER
                    setPadding(0, pad / 2, 0, 0)
                }
            )
            handLabel = Ui.label(context, "", 13f, Ui.MUTED).apply {
                gravity = Gravity.CENTER
                setPadding(0, pad, 0, 0)
                setOnClickListener { askHand() }
            }
            addView(handLabel)
            showHand()
            addView(
                Ui.label(context, "Core ${coreVersion()}", 12f, Ui.OUTLINE).apply {
                    gravity = Gravity.CENTER
                    setPadding(0, pad, 0, 0)
                }
            )
        }
        return centred(column)
    }

    /** A readable column in the middle of a wide tablet. */
    private fun centred(column: android.view.View): android.view.View = android.widget.ScrollView(this).apply {
        setBackgroundColor(Ui.BACKGROUND)
        isFillViewport = true
        addView(
            android.widget.FrameLayout(context).apply {
                addView(
                    column,
                    android.widget.FrameLayout.LayoutParams(
                        minOf(resources.displayMetrics.widthPixels, with(Ui) { dp(560f) }),
                        android.widget.FrameLayout.LayoutParams.WRAP_CONTENT,
                        Gravity.CENTER_HORIZONTAL
                    )
                )
            }
        )
    }

    private fun refresh() {
        val hosts = Core.client(this).pairedHosts()
        hostList.removeAllViews()
        val gap = with(Ui) { dp(10f) }
        for (host in hosts) {
            val card = Ui.card(
                this,
                host.name,
                HostCards.detail(host.lastUsedMs.toLong(), System.currentTimeMillis())
            ) {
                if (!busy) connect(host.code, pair = false, label = host.name)
            }.apply {
                alpha = if (busy) 0.5f else 1f
                setOnLongClickListener {
                    confirmForget(host)
                    true
                }
            }
            hostList.addView(
                card,
                LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT
                ).apply { bottomMargin = gap }
            )
        }
        if (!busy) showNotice(hosts.isNotEmpty())
        cancel.visibility = if (busy) android.view.View.VISIBLE else android.view.View.GONE
    }

    /** The idle status line, again when its notice expires ([Notice.untilMs]). */
    private fun showNotice(hasHosts: Boolean) {
        val now = SystemClock.elapsedRealtime()
        status.removeCallbacks(noticeExpired)
        status.text = HomeStatus.idle(SessionHolder.notice, now, hasHosts, Core.client(this).cablePaused())
        HomeStatus.changesIn(SessionHolder.notice, now)?.let { status.postDelayed(noticeExpired, it) }
    }

    private val noticeExpired = Runnable { refresh() }

    /**
     * Which hand the user draws with. Asked once at the first start; tapping the line on the
     * home screen changes it. Used for the pen's tilt direction where the tablet reports none.
     */
    private fun askHand() {
        val hands = Hand.entries
        AlertDialog.Builder(this)
            .setTitle("Which hand do you draw with?")
            .setItems(hands.map { it.label }.toTypedArray()) { _, i ->
                storage.hand = hands[i]
                StylusMapper.direction.hand = hands[i]
                showHand()
            }
            .show()
    }

    private fun showHand() {
        val hand = storage.hand
        handLabel.text =
            if (hand == null) "Drawing hand: not set (tap to choose)" else "Drawing hand: ${hand.label} (tap to change)"
    }

    /** Long-press on a computer: remove its pairing from this tablet. */
    private fun confirmForget(host: org.inkbridge.core.PairedHost) {
        AlertDialog.Builder(this)
            .setMessage("Forget ${host.name}? You can pair again by scanning its QR code.")
            .setPositiveButton("Forget") { _, _ ->
                runCatching { Core.client(this).forget(host.fingerprint) }
                storage.forgetOpenPad(host.fingerprint)
                refresh()
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun pair(code: String) {
        val info = runCatching { parsePairingCode(code) }.getOrElse {
            // The core says what is wrong with the code; a connection under way goes on.
            SessionHolder.notice = Notice(HomeStatus.failure(it))
            refresh()
            return
        }
        connect(code, pair = true, label = info.addresses.firstOrNull() ?: "computer")
    }

    /**
     * Connects to the computer of [code]. [tapped]: the user asked (a tap, a scanned code), so
     * this tablet takes the computer over from another one in session; otherwise (bringing back
     * a pad after a restart) it doesn't.
     */
    private fun connect(code: String, pair: Boolean, label: String, tapped: Boolean = true) {
        if (busy) return
        busy = true
        SessionHolder.notice = null
        status.text = HomeStatus.connecting(label, pair)
        refresh()
        val metrics = resources.displayMetrics
        val client = Core.client(this)
        val mine = Attempt()
        attempt = mine
        attemptTapped = tapped
        // Once the core has a tablet code (the computer doesn't answer), it shows under the line,
        // for the user to type on the computer.
        val connecting = HomeStatus.connecting(label, pair)
        status.post(
            object : Runnable {
                override fun run() {
                    if (attempt !== mine) return
                    val code = mine.tabletCode()
                    if (code != null) {
                        status.text = connecting + "\n\n" + HomeStatus.tabletCode(code)
                    } else {
                        status.postDelayed(this, CODE_POLL_MS)
                    }
                }
            }
        )
        thread(name = "inkbridge-connect") {
            // The network and the USB cable at once; the first to answer is used.
            val result = runCatching {
                val screen = VideoDecoder.screen(metrics.widthPixels, metrics.heightPixels)
                if (tapped) client.connect(code, pair, screen, mine) else client.reconnect(code, screen, mine)
            }
            runOnUiThread {
                if (attempt !== mine) {
                    // Cancelled: this screen has moved on.
                    result.onSuccess { SessionHolder.release(it) }
                    return@runOnUiThread
                }
                attempt = null
                busy = false
                result.onSuccess { session -> onConnected(session) }.onFailure {
                    if (!tapped && PadReturn.forgetAfterFailedRestore(it)) storage.openPad = null
                    fail(it)
                }
                refresh()
            }
        }
    }

    /**
     * Cancel while connecting: the core stops trying, and this screen is ready again. A pad the
     * app was bringing back is forgotten ([PadReturn.forgetAfterCancelledRestore]).
     */
    private fun cancelConnecting() {
        val running = attempt ?: return
        running.cancel()
        attempt = null
        if (PadReturn.forgetAfterCancelledRestore(attemptTapped)) storage.openPad = null
        busy = false
        refresh()
    }

    private fun onConnected(session: Session) {
        val host = session.host()
        SessionHolder.close()
        SessionHolder.session = session
        SessionHolder.notice = null
        // The code of the computer, to reopen its pad after an app restart.
        val fingerprint = session.computerFingerprint()
        storage.openPad = Core.client(this).pairedHosts().firstOrNull { it.fingerprint == fingerprint }?.code
        status.text = "Connected to ${host.name}" + if (host.usb) " over USB" else ""
        // CLEAR_TOP: a pad this screen was opened above (by a pairing link) ends together with
        // its old session, instead of showing again after Back.
        startActivity(Intent(this, PadActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP))
    }

    private fun fail(t: Throwable) {
        busy = false
        // Stays on the home screen until the next connection.
        SessionHolder.notice = Notice(HomeStatus.failure(t))
        refresh()
    }

    private companion object {
        /** How often the USB watcher looks again while a connection started here runs. */
        const val BUSY_POLL_MS = 500L

        /** How often the connecting screen looks for a tablet code. */
        const val CODE_POLL_MS = 500L

        /** How long one wait for a computer on the cable lasts. */
        const val USB_WAIT_MS = 2000u
    }
}

/** This tablet's name as the computer shows it. */
internal fun deviceName(): String = "${Build.MANUFACTURER} ${Build.MODEL}".trim().replaceFirstChar { it.uppercase() }
