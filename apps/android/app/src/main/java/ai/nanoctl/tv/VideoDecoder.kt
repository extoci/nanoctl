package ai.nanoctl.tv

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.util.Log
import android.view.Choreographer
import android.view.Surface

/** Hardware decoding straight to the screen. */
class VideoDecoder private constructor(
    codec: String, info: MediaCodecInfo, lowLatency: Boolean, surface: Surface,
    private val onPicture: () -> Unit, private val onError: (String) -> Unit,
) {
    val packets = VideoPackets()
    private class Pending(val parts: List<Slice>, val isKey: Boolean, val arrivedNs: Long)

    private val thread = HandlerThread("nanoctl-decoder", Process.THREAD_PRIORITY_URGENT_DISPLAY)
    private val handler: Handler
    private val waiting = ArrayDeque<Pending>()
    private val inputs = ArrayDeque<Int>()
    private val started = HashMap<Long, Long>()
    private var lastRenderedUs = Long.MIN_VALUE
    private var rendered = 0
    private var reversed = 0
    private var lastInputUs = Long.MIN_VALUE
    private var stopped = false
    private var decodeNs = 0L
    private var maxNs = 0L
    private var frames = 0
    private var skipped = 0
    private val pacer = FramePacer(::releaseFrame)
    private val onVsync = object : Choreographer.FrameCallback {
        override fun doFrame(timeNs: Long) {
            if (stopped) return
            pacer.onVsync(timeNs)
            Choreographer.getInstance().postFrameCallback(this)
        }
    }
    @Volatile var size = ""
        private set
    val name: String
    private val decoder: MediaCodec

    class Times(val frames: Int, val skipped: Int, val averageMs: Double, val maxMs: Double,
                val waitMs: Double, val staleTotal: Int, val renderedTotal: Int, val reversedTotal: Int)

    init {
        val mime = mime(codec)
        name = info.name
        val capabilities = info.getCapabilitiesForType(mime)
        val format = MediaFormat.createVideoFormat(mime, 1920, 1080)
        // The PC changes the picture size to fit the connection.
        if (capabilities.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_AdaptivePlayback)) {
            format.setInteger(MediaFormat.KEY_MAX_WIDTH, 3840)
            format.setInteger(MediaFormat.KEY_MAX_HEIGHT, 2160)
        }
        format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 4 * 1024 * 1024)
        if (lowLatency) {
            // Some TV firmware accepts the standard hint without advertising the feature.
            if (Build.VERSION.SDK_INT >= 30 && (codec == "av1" || info.supportsLowLatency(mime))) {
                format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            if (name.contains("amlogic", true)) format.setInteger("vendor.low-latency.enable", 1)
            if (codec == "av1" && !info.supportsLowLatency(mime)) {
                if (name.contains("amlogic", true) || name.contains("mtk", true)) {
                    format.setInteger("vdec-lowlatency", 1)
                }
                if (name.contains("qti", true) || name.contains("qcom", true)) {
                    format.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                }
            }
        }
        decoder = MediaCodec.createByCodecName(name)
        try {
            thread.start()
            handler = Handler(thread.looper)
            decoder.setCallback(object : MediaCodec.Callback() {
                override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
                    if (stopped) return
                    inputs.add(index)
                    feed()
                }

                override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                    if (stopped) return
                    val now = System.nanoTime()
                    started.remove(info.presentationTimeUs)?.let {
                        decodeNs += now - it
                        maxNs = maxOf(maxNs, now - it)
                    }
                    started.keys.removeAll { it < info.presentationTimeUs }
                    frames++
                    pacer.offer(index, now, info.presentationTimeUs)
                }

                override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
                    fun edge(low: String, high: String, whole: String) =
                        if (format.containsKey(high)) format.getInteger(high) - format.getInteger(low) + 1
                        else format.getInteger(whole)
                    size = "${edge("crop-left", "crop-right", MediaFormat.KEY_WIDTH)}×" +
                        "${edge("crop-top", "crop-bottom", MediaFormat.KEY_HEIGHT)}"
                }

                override fun onError(codec: MediaCodec, error: MediaCodec.CodecException) {
                    if (!stopped) onError(error.diagnosticInfo)
                }
            }, handler)
            decoder.configure(format, surface, null, 0)
            // These callbacks can arrive in batches. Compare picture timestamps, not callback times.
            decoder.setOnFrameRenderedListener({ _, ptsUs, _ ->
                if (!stopped && ptsUs != Long.MAX_VALUE) {
                    if (ptsUs < lastRenderedUs) reversed++
                    lastRenderedUs = ptsUs
                    rendered++
                    reveal()
                }
            }, handler)
            decoder.start()
            handler.post { Choreographer.getInstance().postFrameCallback(onVsync) }
        } catch (error: Exception) {
            try { decoder.release() } finally { thread.quitSafely() }
            throw error
        }
    }

    private var revealed = false
    private var awaitingRender = false

    private fun reveal() {
        if (revealed || stopped) return
        revealed = true
        onPicture()
    }

    private fun releaseFrame(index: Int, target: Long?) {
        if (target != null) {
            decoder.releaseOutputBuffer(index, target)
            if (!awaitingRender) {
                awaitingRender = true
                // Some Android TV decoders batch or omit rendered callbacks.
                handler.postDelayed(::reveal, 250)
            }
        } else {
            skipped++
            decoder.releaseOutputBuffer(index, false)
        }
    }

    fun decode(parts: List<Slice>, isKey: Boolean) {
        val pending = Pending(parts, isKey, System.nanoTime())
        handler.post {
            if (stopped) return@post
            if (isKey) waiting.clear()
            waiting.add(pending)
            feed()
            if (waiting.size > 30) {
                waiting.clear()
                onError("The decoder is too slow")
            }
        }
    }

    private fun feed() {
        while (waiting.isNotEmpty() && inputs.isNotEmpty()) {
            val frame = waiting.removeFirst()
            val index = inputs.removeFirst()
            val buffer = decoder.getInputBuffer(index) ?: continue
            val length = frame.parts.sumOf { it.length }
            if (length > buffer.capacity()) {
                inputs.addFirst(index)
                onError("A frame is too large")
                return
            }
            frame.parts.forEach { buffer.put(it.data, it.offset, it.length) }
            packets.recycle(frame.parts)
            // Frames released together after packet repair can share a microsecond.
            val time = maxOf(frame.arrivedNs / 1000, lastInputUs + 1)
            lastInputUs = time
            started[time] = frame.arrivedNs
            decoder.queueInputBuffer(index, 0, length, time, if (frame.isKey) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
        }
    }

    fun takeTimes(onTimes: (Times) -> Unit) {
        handler.post {
            onTimes(Times(frames, skipped, if (frames == 0) 0.0 else decodeNs / 1e6 / frames, maxNs / 1e6,
                pacer.takeWaitMs(), pacer.staleOutputs, rendered, reversed))
            decodeNs = 0
            maxNs = 0
            frames = 0
            skipped = 0
        }
    }

    /** Returns only when the screen is no longer used. */
    fun stop() {
        handler.post {
            stopped = true
            Choreographer.getInstance().removeFrameCallback(onVsync)
            runCatching { decoder.stop() }
            try { decoder.release() } finally { thread.quitSafely() }
        }
        thread.join(2_000)
    }

    companion object {
        fun mime(codec: String) = when (codec) {
            "av1" -> MediaFormat.MIMETYPE_VIDEO_AV1
            "hevc" -> MediaFormat.MIMETYPE_VIDEO_HEVC
            else -> MediaFormat.MIMETYPE_VIDEO_AVC
        }

        private fun MediaCodecInfo.supportsLowLatency(mime: String) =
            Build.VERSION.SDK_INT >= 30 && getCapabilitiesForType(mime)
                .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)

        private fun hardware(mime: String) =
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { info ->
                !info.isEncoder && info.isHardwareAccelerated && !info.name.endsWith(".secure") &&
                    info.supportedTypes.any { it.equals(mime, true) }
            }

        fun open(codec: String, surface: Surface, onPicture: () -> Unit, onError: (String) -> Unit): VideoDecoder {
            val mime = mime(codec)
            val candidates = hardware(mime)
            val default = candidates.firstOrNull() ?: error("This device cannot decode $codec")
            if (codec != "av1") {
                return VideoDecoder(codec, default, true, surface, onPicture, onError)
            }
            // A dedicated low-latency component can follow the system default in the list.
            val preferred = candidates.firstOrNull { it.supportsLowLatency(mime) } ?: default
            return try {
                VideoDecoder(codec, preferred, true, surface, onPicture, onError)
            } catch (error: Exception) {
                Log.w("nanoctl", "Cannot start low-latency AV1 on ${preferred.name}, retrying ${default.name}", error)
                VideoDecoder(codec, default, false, surface, onPicture, onError)
            }
        }

        /** Amlogic's AV1 decoder holds each frame until the next one arrives, so HEVC comes first. */
        fun supported(): List<String> = listOf("hevc", "av1", "h264").filter { hardware(mime(it)).isNotEmpty() }
    }
}
