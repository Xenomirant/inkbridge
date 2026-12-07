package org.inkbridge.android

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import org.inkbridge.core.ClientScreen
import org.inkbridge.core.EncodedVideoFrame
import org.inkbridge.core.Session

/**
 * Decodes the computer's H.264 stream onto a [Surface] with the platform's
 * hardware decoder, tuned for latency:
 * - `KEY_LOW_LATENCY` (Android 11+, our minimum): no decoder-side buffering;
 * - every decoded frame is rendered the moment it's available (no
 *   presentation-time scheduling, no jitter buffer: this is a LAN);
 * - the decoder is (re)created on a keyframe whenever the picture size
 *   changes (rotation), and recovers from errors by requesting a keyframe;
 * - decoders that refuse a latency key start with a plainer format
 *   ([DecoderVariant], [firstThatStarts]). If none starts, starts wait a
 *   little longer each time ([StartBackoff]).
 */
class VideoDecoder(private val session: Session, private val surface: Surface) {

    @Volatile private var running = false
    private var thread: Thread? = null

    // Owned by the decoder thread, which releases it when its loop ends.
    // stop() releases it only once that thread has ended.
    private var codec: MediaCodec? = null
    private var width = 0
    private var height = 0
    private val info = MediaCodec.BufferInfo()

    // Time each frame spends in the decoder (logged for latency work).
    private val queuedAt = HashMap<Long, Long>()
    private var decodeCount = 0
    private var decodeSum = 0.0
    private var decodeMax = 0.0

    /** Frames given to the decoder that it hasn't returned yet. */
    private var pending = 0

    private val backoff = StartBackoff()

    /** Why there is no picture, for the pad's status; null while the decoder runs. */
    @Volatile var problem: String? = null
        private set

    fun start() {
        if (running) return
        running = true
        thread = Thread(::loop, "inkbridge-decoder").apply { start() }
    }

    /**
     * Asks the decoder thread to end. If it ends within the wait, the decoder
     * is released here. Otherwise (a slow start still running) the thread
     * releases it itself when it ends, so the two never use it at once.
     */
    fun stop() {
        running = false
        val t = thread
        t?.join(500)
        thread = null
        if (t?.isAlive != true) release()
    }

    private fun loop() {
        try {
            session.requestKeyframe() // start from a clean picture
            while (running) step()
        } finally {
            release() // also a decoder that started after stop() gave up waiting
        }
    }

    // Any failure of the decoder or the session's video resynchronises the
    // stream with a new keyframe instead of ending it.
    @Suppress("TooGenericExceptionCaught")
    private fun step() {
        // After a failed start, try again with a fresh keyframe.
        if (backoff.due(nowMs())) session.requestKeyframe()
        // While the decoder still holds a frame, come back quickly to
        // show it: otherwise it would wait for the next frame to arrive,
        // which on a still screen can be much later.
        try {
            val frame = session.nextVideoFrame(if (pending > 0) 4u else 100u)
            if (frame == null) drain(0) else decode(frame)
        } catch (e: Exception) {
            if (!running) return
            Log.w(TAG, "decoder error, resynchronising", e)
            release()
            session.requestKeyframe()
        }
    }

    private fun decode(frame: EncodedVideoFrame) {
        val w = frame.width.toInt()
        val h = frame.height.toInt()
        if (codec == null || w != width || h != height) {
            if (backoff.waiting(nowMs())) return // the last start failed: not yet
            if (!frame.keyframe) return // wait for a keyframe to (re)start cleanly
            release()
            codec = create(w, h) ?: return
            width = w
            height = h
            // SPS/PPS go in first as codec configuration.
            val nals = splitAnnexB(frame.data)
            val config = nals.filter { it.type == NAL_SPS || it.type == NAL_PPS }
            if (config.isNotEmpty()) queue(concat(frame.data, config), 0L, MediaCodec.BUFFER_FLAG_CODEC_CONFIG)
        }
        val flags = if (frame.keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
        if (queue(frame.data, frame.captureTUs.toLong(), flags)) pending++
        drain(0)
    }

    /**
     * A started decoder for [w]x[h], or null when none starts: then starts wait
     * ([backoff]) and the pad shows [problem].
     */
    @Suppress("TooGenericExceptionCaught") // every way of failing leads to the backoff
    private fun create(w: Int, h: Int): MediaCodec? {
        val name = decoderName(w, h)
        val key = name ?: DEFAULT_DECODER
        val (decoder, variant) = try {
            firstThatStarts(DecoderVariant.startingAt(remembered.startFrom(key)), CodecStarter(name, w, h))
        } catch (e: Exception) {
            if (!running) return null
            val wait = backoff.failed(nowMs())
            Log.w(TAG, "no decoder format started for ${w}x$h, next try in $wait ms", e)
            problem = "The video decoder won't start"
            return null
        }
        if (!running) {
            // Stopped while starting: nobody will use or release it.
            runCatching { decoder.release() }
            return null
        }
        backoff.started()
        problem = null
        remembered.started(key, variant)
        if (variant == DecoderVariant.TUNED) {
            Log.i(TAG, "decoder ${decoder.name} for ${w}x$h (${variant.label})")
        } else {
            Log.w(TAG, "decoder ${decoder.name} for ${w}x$h started only ${variant.label}")
        }
        if (!decoder.codecInfo.isHardwareAccelerated) {
            Log.w(TAG, "decoder ${decoder.name} is software-only: expect a slower picture")
        }
        return decoder
    }

    /**
     * Some chips have a separate low-latency decoder that the default choice
     * skips: ask for one that supports the feature. Otherwise the first
     * hardware decoder that takes this picture size, so that a portrait
     * picture the first listed decoder doesn't take falls to another hardware
     * decoder and never quietly to a software one. Null when neither exists:
     * then [MediaCodec.createDecoderByType] chooses, as before.
     */
    private fun decoderName(w: Int, h: Int): String? {
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
        val wanted = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h)
        val lowLatency = runCatching {
            val withFeature = MediaFormat(wanted).apply {
                setFeatureEnabled(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency, true)
            }
            list.findDecoderForFormat(withFeature)
        }.getOrNull()
        return lowLatency ?: runCatching {
            list.codecInfos.firstOrNull { info ->
                !info.isEncoder && !info.isAlias && info.isHardwareAccelerated &&
                    MediaFormat.MIMETYPE_VIDEO_AVC in info.supportedTypes &&
                    info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).isFormatSupported(wanted)
            }?.name
        }.getOrNull()
    }

    /** Maps [DecoderVariant]s onto `MediaFormat` and `MediaCodec` for [firstThatStarts]. */
    private inner class CodecStarter(val name: String?, val w: Int, val h: Int) : VariantStarter<MediaCodec> {
        override fun open(): MediaCodec = if (name != null) {
            MediaCodec.createByCodecName(name)
        } else {
            MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        }

        override fun start(candidate: MediaCodec, variant: DecoderVariant) {
            candidate.configure(format(w, h, variant), surface, null, 0)
            candidate.start()
        }

        // A decoder that failed to start still holds a hardware instance.
        override fun release(candidate: MediaCodec) {
            runCatching { candidate.release() }
        }

        override fun keepTrying(): Boolean = running && surface.isValid

        override fun isTransient(error: Exception): Boolean = error is MediaCodec.CodecException && error.isTransient

        override fun failed(variant: DecoderVariant, error: Exception) {
            Log.w(TAG, "decoder ${name ?: "(default)"} refused ${variant.label} for ${w}x$h", error)
        }
    }

    private fun format(w: Int, h: Int, variant: DecoderVariant): MediaFormat =
        MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(MediaFormat.KEY_PRIORITY, 0) // real-time
            // Some hardware decoders assume a 1920x1080 landscape limit unless
            // told the picture size, and refuse to start for taller pictures.
            setInteger(MediaFormat.KEY_MAX_WIDTH, w)
            setInteger(MediaFormat.KEY_MAX_HEIGHT, h)
            if (variant.lowLatency) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            // Run the decoder at full speed instead of pacing it to the frame rate.
            if (variant.operatingRate) setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
            // Hand frames out in decode order at once (the stream has no
            // reordering). These vendor keys are Qualcomm's. Other decoders
            // usually ignore unknown keys, but some reject one and fail to
            // start, which is why there are plainer [DecoderVariant]s.
            if (variant.vendorKeys) {
                setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                setInteger("vendor.qti-ext-dec-picture-order.enable", 1)
            }
        }

    /** Hands data to the decoder; false if it had no room. */
    private fun queue(data: ByteArray, ptsUs: Long, flags: Int): Boolean {
        val c = codec ?: return false
        val index = c.dequeueInputBuffer(20_000)
        if (index < 0) return false // decoder saturated: drop (the next keyframe heals)
        val buf = c.getInputBuffer(index) ?: return false
        buf.clear()
        buf.put(data)
        c.queueInputBuffer(index, 0, data.size, ptsUs, flags)
        if (flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) queuedAt[ptsUs] = System.nanoTime()
        return true
    }

    /**
     * Renders every decoded frame immediately, waiting up to [waitUs] for
     * the first one.
     */
    private fun drain(waitUs: Long) {
        val c = codec ?: return
        var wait = waitUs
        while (true) {
            val index = c.dequeueOutputBuffer(info, wait)
            if (index == MediaCodec.INFO_TRY_AGAIN_LATER) return
            if (index < 0) continue // format or buffers changed: keep going
            c.releaseOutputBuffer(index, true)
            // presentationTimeUs carries the computer's capture time.
            session.framePresented(info.presentationTimeUs.toULong())
            queuedAt.remove(info.presentationTimeUs)?.let { t ->
                val ms = (System.nanoTime() - t) / 1e6
                decodeSum += ms
                if (ms > decodeMax) decodeMax = ms
                if (++decodeCount == 120) {
                    Log.d(TAG, "decode %.1f ms avg, %.1f max over 120 frames".format(decodeSum / 120, decodeMax))
                    decodeCount = 0
                    decodeSum = 0.0
                    decodeMax = 0.0
                }
            }
            if (queuedAt.size > 64) queuedAt.clear()
            if (pending > 0) pending--
            wait = 0
        }
    }

    private fun release() {
        codec?.let {
            runCatching { it.stop() }
            runCatching { it.release() }
        }
        codec = null
        pending = 0
        width = 0
        height = 0
    }

    private data class Nal(val start: Int, val end: Int, val type: Int)

    /** Length of the start code at `i` (00 00 01 or 00 00 00 01), or 0 if there is none. */
    private fun startCodeLength(d: ByteArray, i: Int): Int = when {
        d[i].toInt() != 0 || d[i + 1].toInt() != 0 -> 0
        d[i + 2].toInt() == 1 -> 3
        d[i + 2].toInt() == 0 && d[i + 3].toInt() == 1 -> 4
        else -> 0
    }

    /** Splits an Annex-B access unit into NAL units (offsets include start codes). */
    private fun splitAnnexB(d: ByteArray): List<Nal> {
        val starts = ArrayList<Int>()
        var i = 0
        while (i + 3 < d.size) {
            val code = startCodeLength(d, i)
            if (code > 0) {
                starts += i
                i += code
            } else {
                i++
            }
        }
        return starts.mapIndexed { n, s ->
            val payload = if (d[s + 2].toInt() == 1) s + 3 else s + 4
            Nal(s, if (n + 1 < starts.size) starts[n + 1] else d.size, d[payload].toInt() and 0x1F)
        }
    }

    private fun concat(d: ByteArray, nals: List<Nal>): ByteArray =
        nals.fold(ByteArray(0)) { acc, n -> acc + d.copyOfRange(n.start, n.end) }

    companion object {
        /**
         * The screen size plus the largest picture this device's H.264
         * decoder accepts, which the computer must not exceed. Many tablets
         * stop at 1920x1088 (either way up) even with a larger screen.
         */
        fun screen(width: Int, height: Int): ClientScreen {
            val limit = runCatching {
                val codecs = MediaCodecList(MediaCodecList.REGULAR_CODECS)
                val probe = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, 1280, 720)
                val name = codecs.findDecoderForFormat(probe)
                val video = codecs.codecInfos.first { it.name == name }
                    .getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).videoCapabilities
                val long = video.supportedWidths.upper
                long to video.getSupportedHeightsFor(long).upper
            }.getOrNull()
            val long = maxOf(limit?.first ?: 0, limit?.second ?: 0)
            val short = minOf(limit?.first ?: 0, limit?.second ?: 0)
            Log.i(TAG, "decoder limit ${long}x$short, screen ${width}x$height")
            return ClientScreen(width.toUInt(), height.toUInt(), long.toUInt(), short.toUInt())
        }

        private const val TAG = "InkbridgeVideo"

        /** Per decoder name, the variant to start from (survives surface recreation). */
        private val remembered = VariantMemory()

        /** The [remembered] key when [MediaCodec.createDecoderByType] chooses the decoder. */
        private const val DEFAULT_DECODER = "(default)"

        private fun nowMs(): Long = SystemClock.elapsedRealtime()
        private const val NAL_SPS = 7
        private const val NAL_PPS = 8
    }
}
