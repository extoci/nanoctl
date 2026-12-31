package ai.nanoctl.tv

import android.os.Handler
import android.os.Looper
import android.os.Process
import android.util.Log
import android.view.Surface
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString.Companion.toByteString
import org.json.JSONArray
import org.json.JSONObject
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.SocketTimeoutException
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit

/** One stream. Callbacks run on the main thread and stop after `stop`. */
class Session(
    private val host: String,
    private val surface: Surface,
    private val codecs: List<String>,
    private val picture: Picture,
    @Volatile private var soundEnabled: Boolean,
    private val listener: Listener,
) {
    interface Listener {
        fun onOptions()
        fun onStartingVideo()
        fun onStats(text: String)
        fun onRumble(effect: Rumble)
        fun onStreaming()
        fun onEnded(reason: String, retry: Boolean)
    }

    private val main = Handler(Looper.getMainLooper())
    private val sender = Executors.newSingleThreadScheduledExecutor { Thread({
        // Controller reports leave from here, and must not wait behind other apps.
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
        it.run()
    }, "nanoctl-send") }
    private var webSocket: WebSocket? = null
    @Volatile private var receiver: Thread? = null
    private var token = 0L
    @Volatile private var socket: DatagramSocket? = null
    @Volatile private var connected = false
    @Volatile private var ended = false
    @Volatile private var rttMs = 0.0
    @Volatile private var route = "tailnet"
    @Volatile private var decoderFault = false
    private var pads: Map<Int, Pad> = emptyMap()
    private var padSequence = 0
    private val named = HashMap<Int, Pair<Int, Boolean>>()
    private var lastFullAt = 0L
    private var lastPadsNs = 0L
    private var padRetry: ScheduledFuture<*>? = null
    @Volatile private var binaryInput = false
    private var namesPads = false
    private var asksRoute = false

    var displays = emptyMap<String, String>()
        private set
    var outputs = emptyMap<String, String>()
        private set
    var recording: Boolean? = null
        private set
    var availableCodecs = emptyList<String>()
        private set
    var currentCodec = ""
        private set
    @Volatile var failedDecoder: String? = null
        private set
    @Volatile private var shown = false
    private val startupTimeout = Runnable { if (!shown) end("The PC did not start video in time.", true) }

    fun quality(value: Picture) {
        val json = JSONObject().put("type", "quality").put("maxFps", value.fps)
            .put("maxWidth", value.width).put("maxHeight", value.height)
        value.kbps?.let { json.put("maxBitrateKbps", it) }
        sendReliable(json.toString().toByteArray())
    }

    fun audio(enabled: Boolean) {
        soundEnabled = enabled
        sendReliable(byteArrayOf(9, if (enabled) 1 else 0))
    }

    fun display(id: String) {
        val bytes = id.toByteArray()
        if (bytes.size in 1..255) sendReliable(byteArrayOf(10, bytes.size.toByte()) + bytes)
    }

    fun output(id: String?) {
        webSocket?.send(JSONObject().put("type", "select-audio-output").put("outputId", id ?: JSONObject.NULL).toString())
    }

    fun record(enabled: Boolean) {
        webSocket?.send(JSONObject().put("type", "recording").put("enabled", enabled).toString())
    }

    private fun options(items: JSONArray?) = buildMap {
        if (items == null) return@buildMap
        for (i in 0 until items.length()) {
            val item = items.optJSONObject(i) ?: continue
            val id = item.optString("id")
            if (id.isNotBlank()) put(id, item.optString("name", id))
        }
    }

    fun start() {
        main.postDelayed(startupTimeout, 20_000)
        val maxFps = picture.fps
        val limit = picture.kbps?.let { "&maxBitrateKbps=$it" }.orEmpty()
        val url = origin(host)
        val offer = "udp=1&codecs=${codecs.joinToString(",")}&audio=1"
        val request = Request.Builder().url("$url/v1/connect?$offer&maxFps=$maxFps$limit")
            .header("Origin", url).build()
        webSocket = client.newWebSocket(request, object : WebSocketListener() {
            override fun onMessage(webSocket: WebSocket, text: String) {
                try {
                    receive(webSocket, JSONObject(text))
                } catch (error: Exception) {
                    end("Unexpected answer from the PC: ${error.message}", false)
                }
            }

            override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                webSocket.close(1000, null)
                end("The PC closed the connection", true)
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                if (t is javax.net.ssl.SSLException) return end("Check HTTPS and the full Tailscale name on the PC.", false)
                if (response?.code == 403) return end("The PC did not allow this device", false)
                end("Cannot reach $host. Is Tailscale on?", true)
            }
        })
    }

    private fun receive(webSocket: WebSocket, message: JSONObject) {
        when (message.getString("type")) {
            "hello" -> {
                val info = message.getJSONObject("host")
                val capabilities = info.getJSONObject("capabilities")
                val common = VideoDecoder.supported().filter { codec ->
                    val list = capabilities.optJSONArray("codecs") ?: return@filter codec == "h264"
                    (0 until list.length()).any { list.getString(it) == codec }
                }
                val screens = options(info.optJSONArray("displays") ?: capabilities.optJSONArray("displays"))
                val audioOutputs = options(capabilities.optJSONArray("audioOutputs"))
                post {
                    availableCodecs = common
                    displays = screens
                    outputs = audioOutputs
                    listener.onOptions()
                }
                if (capabilities.optBoolean("liveRecording")) webSocket.send("""{"type":"recording"}""")
                binaryInput = capabilities.optBoolean("binaryWebSocketInput")
                namesPads = capabilities.optBoolean("gamepadExtended")
                asksRoute = capabilities.optBoolean("route")
                post { listener.onStartingVideo() }
                message.optJSONObject("udp")?.let {
                    ready(it)
                    return
                }
                val offered = codecs.filter { it in common }
                if (offered.isEmpty()) return end("The PC and TV have no compatible video codec.", false)
                webSocket.send(JSONObject().put("type", "udp-start")
                    .put("codecs", JSONArray(offered)).put("audio", true)
                    .put("maxFps", picture.fps).put("maxBitrateKbps", picture.kbps).toString())
            }
            "udp-ready" -> ready(message)
            "recording" -> post {
                recording = message.optBoolean("enabled")
                listener.onOptions()
            }
            "audio-outputs" -> post {
                outputs = options(message.optJSONArray("outputs"))
                listener.onOptions()
            }
            "route" -> route = when (message.optString("route")) {
                "local" -> "tailnet, local network"
                "direct" -> "tailnet, direct"
                "relay" -> "tailnet, relay ${message.optString("relay")}".trim()
                else -> route
            }
            "end" -> {
                val reason = message.optString("reason")
                // Another device took over. Taking it back would start a fight.
                end(if (reason == "replaced") "${message.optString("by").ifBlank { "Another device" }} took over. Select the PC to reconnect." else "The PC ended the session ($reason)", false)
            }
        }
    }

    private fun ready(message: JSONObject) {
        if (ended || receiver != null) return
        val codec = message.getString("codec")
        if (codec !in codecs) return end("The PC chose an unsupported codec.", false)
        post { currentCodec = codec }
        token = java.lang.Long.parseUnsignedLong(message.getString("token"), 16)
        val address = InetSocketAddress(InetAddress.getByName(message.getString("address")), message.getInt("port"))
        if (ended) return
        synchronized(this) {
            if (ended) return
            receiver = Thread({ stream(address, codec) }, "nanoctl-receive").apply { start() }
        }
    }

    private fun stream(address: InetSocketAddress, codec: String) {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
        var decoder: VideoDecoder? = null
        var audio: AudioPlayer? = null
        try {
            DatagramSocket().use { udp ->
                udp.receiveBufferSize = 4 * 1024 * 1024
                udp.connect(address)
                socket = udp
                decoder = VideoDecoder.open(codec, surface, {
                    shown = true
                    post { listener.onStreaming() }
                }) {
                    Log.w(TAG, "decoder: $it")
                    if (shown) decoderFault = true else {
                        failedDecoder = codec
                        end("The TV could not decode ${codec.uppercase()}.", true)
                    }
                }
                audio = AudioPlayer()
                receiveLoop(udp, codec, decoder!!, audio)
            }
        } catch (error: Exception) {
            if (!ended) {
                if (socket != null && decoder == null) failedDecoder = codec
                Log.w(TAG, "stream", error)
                end("The stream stopped: ${error.message}", true)
            }
        } finally {
            connected = false
            decoder?.stop()
            audio?.stop()
        }
    }

    private fun receiveLoop(udp: DatagramSocket, codec: String, decoder: VideoDecoder, audio: AudioPlayer?) {
        val feedback = ControllerFeedback()
        val progress = VideoProgress()
        var receivedFrame = false
        val frames = FrameAssembler(
            onFrame = { parts, isKey ->
                receivedFrame = true
                decoder.decode(parts, isKey)
            },
            requestRepair = { sequence, missing -> send(Wire.VIDEO_REPAIR, Wire.repair(sequence, missing)) },
            requestKeyframe = { send(Wire.KEYFRAME_REQUEST) },
        )
        val started = now()
        var heard = started
        var helloAt = 0L
        var pingAt = 0L
        var statsAt = started
        var maintainAt = 0L
        var bytes = 0L
        var data = decoder.packets.acquire()
        val packet = DatagramPacket(data, data.size)
        udp.soTimeout = 4
        while (!ended) {
            packet.length = data.size
            val got = try { udp.receive(packet); true } catch (_: SocketTimeoutException) { false }
            val now = now()
            if (got) {
                val length = packet.length
                val body = length - Wire.HEADER
                when (Wire.kind(data, length, token)) {
                    Wire.HELLO_ACK -> {
                        heard = now
                        if (!connected) {
                            connected = true
                            Log.i(TAG, "connected: $codec on ${decoder.name}")
                            quality(picture)
                            // The PC sends no sound until it is asked to.
                            audio(soundEnabled)
                            sender.execute { if (pads.isNotEmpty()) sendFull() }
                            sender.scheduleWithFixedDelay(::keepPads, 50, 50, TimeUnit.MILLISECONDS)
                            if (asksRoute) sender.scheduleWithFixedDelay({
                                webSocket?.send("""{"type":"route"}""")
                            }, 3, 30, TimeUnit.SECONDS)
                        }
                    }
                    Wire.PONG -> {
                        heard = now
                        if (body >= 8) {
                            val sent = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN).getLong(Wire.HEADER)
                            val sample = (System.nanoTime() - sent) / 1e6
                            rttMs = if (rttMs == 0.0) sample else rttMs * 0.8 + sample * 0.2
                            frames.rttMs = rttMs
                            send(Wire.RTT_REPORT, Wire.buffer(2).putShort(sample.toInt().coerceIn(0, 65535).toShort()).array())
                        }
                    }
                    Wire.VIDEO_FEC -> {
                        heard = now
                        bytes += length
                        frames.parity(data, Wire.HEADER, body, now)
                    }
                    Wire.VIDEO -> {
                        heard = now
                        bytes += length
                        progress.receipt(data, length)?.let { send(Wire.VIDEO_PROGRESS, it) }
                        frames.receive(data, Wire.HEADER, body, now)
                        // The frame keeps this array until it is decoded.
                        data = decoder.packets.acquire()
                        packet.data = data
                    }
                    Wire.FEEDBACK, Wire.HAPTICS -> {
                        feedback.receive(data, length)?.let { effect -> post { listener.onRumble(effect) } }
                    }
                    Wire.AUDIO -> {
                        heard = now
                        bytes += length
                        if (soundEnabled && body > 8) {
                            val sequence = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN).getInt(Wire.HEADER)
                            audio?.receive(sequence, data.copyOfRange(Wire.HEADER + 8, length))
                        }
                    }
                }
            }
            if (!shown && now - started > 12_000) {
                if (receivedFrame) failedDecoder = codec
                return end("No video from the PC", true)
            }
            if (!connected && now - helloAt >= 50) {
                helloAt = now
                send(Wire.HELLO)
                if (now - started > 8_000) return end("Video could not connect", true)
            }
            if (!connected) continue
            if (now - heard > 6_000) return end("Connection lost", true)
            if (now - pingAt >= 250) {
                pingAt = now
                send(Wire.PING, Wire.long(System.nanoTime()))
            }
            if (decoderFault) {
                decoderFault = false
                frames.reset(now)
            }
            if (now - maintainAt >= 4) {
                maintainAt = now
                frames.maintain(now)
            }
            if (now - statsAt >= 1_000) {
                val seconds = (now - statsAt) / 1000.0
                val (received, lost) = frames.takeStats()
                send(Wire.LINK_STATS, Wire.linkStats(received, lost, rttMs.toInt()))
                val mbps = bytes * 8 / seconds / 1e6
                bytes = 0
                statsAt = now
                val sound = audio?.takeStats() ?: "muted"
                decoder.takeTimes { times ->
                    val text = "%s · %s · %.0f fps · %.1f Mbps\n%.0f ms network · %.0f ms decode (max %.0f) · %s · lost %d"
                        .format(codec, decoder.size, times.frames / seconds, mbps, rttMs, times.averageMs, times.maxMs, route, lost)
                    Log.i(TAG, "${text.replace('\n', ' ')} · skipped ${times.skipped} · $sound" +
                        " · %.1f ms to refresh".format(times.waitMs) +
                        " · totals stale=${times.staleTotal} rendered=${times.renderedTotal} reversed=${times.reversedTotal}")
                    post { listener.onStats(text) }
                }
            }
        }
    }

    /** Any thread. A lost packet is repaired by later ones. */
    private fun send(kind: Int, payload: ByteArray = ByteArray(0)) {
        val udp = socket ?: return
        val packet = Wire.packet(kind, token, payload)
        runCatching { udp.send(DatagramPacket(packet, packet.size)) }
    }

    fun setPads(next: Map<Int, Pad>) {
        if (sender.isShutdown) return
        sender.execute {
            val plugged = next.keys != pads.keys || next.any { (slot, pad) -> pad.kind != pads[slot]?.kind || pad.rumble != pads[slot]?.rumble }
            val pressed = next.any { (slot, pad) -> !pad.samePresses(pads[slot]) }
            pads = next
            if (!connected || ended) return@execute
            // Some controllers report 800 times a second. The waiting repeat carries the newest stick position.
            if (!plugged && !pressed && padRetry?.isDone == false && System.nanoTime() - lastPadsNs < 3_000_000) return@execute
            lastPadsNs = System.nanoTime()
            if (plugged) sendFull() else sendSparse()
            padRetry?.cancel(false)
            // One lost packet must not swallow a button press.
            synchronized(this) {
                if (!ended) padRetry = sender.schedule({ sendSparse() }, 5, TimeUnit.MILLISECONDS)
            }
        }
    }

    private fun sendSparse() {
        if (pads.isNotEmpty()) send(Wire.INPUT, Pad.sparse(padSequence++, pads))
    }

    private fun sendFull() {
        lastFullAt = now()
        named.keys.retainAll(pads.keys)
        if (namesPads) pads.forEach { (slot, pad) ->
            val identity = pad.kind to pad.rumble
            if (named.put(slot, identity) != identity) sendReliable(Pad.arrival(slot, pad.kind, identity.second))
        }
        sendReliable(Pad.full(padSequence++, pads))
    }

    private fun sendReliable(data: ByteArray) {
        if (binaryInput) {
            webSocket?.send(data.toByteString())
        } else {
            webSocket?.send(JSONObject().put("type", "udp-control")
                .put("base64", data.toByteString().base64()).toString())
        }
    }

    private fun keepPads() {
        if (pads.isEmpty()) return
        // The PC needs a complete report before it accepts the short ones.
        if (now() - lastFullAt >= 2_000) sendFull() else sendSparse()
    }

    @Synchronized private fun end(reason: String, retry: Boolean) {
        if (ended) return
        ended = true
        Log.i(TAG, "ended: $reason")
        main.post { if (!released) listener.onEnded(reason, retry) }
    }

    private var released = false

    private fun post(block: () -> Unit) {
        main.post { if (!released) block() }
    }

    /** Detach callbacks immediately. The next session waits off the UI thread for the receiver. */
    @Synchronized fun stop(): Thread? {
        main.removeCallbacks(startupTimeout)
        released = true
        ended = true
        webSocket?.send("""{"type":"end"}""")
        webSocket?.close(1000, null)
        socket?.close()
        sender.shutdown()
        return receiver
    }

    companion object {
        private const val TAG = "nanoctl"
        private val client = OkHttpClient.Builder().connectTimeout(8, TimeUnit.SECONDS)
            .readTimeout(0, TimeUnit.SECONDS).pingInterval(10, TimeUnit.SECONDS).build()

        private fun now() = System.nanoTime() / 1_000_000
    }
}
