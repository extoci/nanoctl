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
    private val maxFps: Int,
    private val listener: Listener,
) {
    interface Listener {
        fun onStatus(text: String)
        fun onStats(text: String)
        fun onStreaming()
        fun onEnded(reason: String, retry: Boolean)
    }

    private val main = Handler(Looper.getMainLooper())
    private val sender = Executors.newSingleThreadScheduledExecutor { Thread(it, "nanoctl-send") }
    private var webSocket: WebSocket? = null
    private var receiver: Thread? = null
    private var token = 0L
    @Volatile private var socket: DatagramSocket? = null
    @Volatile private var connected = false
    @Volatile private var ended = false
    @Volatile private var rttMs = 0.0
    @Volatile private var route = "tailnet"
    @Volatile private var decoderFault = false
    private var pads: Map<Int, Pad> = emptyMap()
    private var padSequence = 0
    private val named = HashMap<Int, Int>()
    private var lastFullAt = 0L
    private var padRetry: ScheduledFuture<*>? = null
    private var binaryInput = false
    private var namesPads = false
    private var asksRoute = false

    fun start() {
        val url = "https://$host:$PORT"
        val request = Request.Builder().url("$url/v1/connect?maxFps=$maxFps&maxBitrateKbps=$MAX_KBPS")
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
                if (response?.code == 403) return end("The PC did not allow this device", false)
                end("Cannot reach $host. Is Tailscale on?", true)
            }
        })
    }

    private fun receive(webSocket: WebSocket, message: JSONObject) {
        when (message.getString("type")) {
            "hello" -> {
                val capabilities = message.getJSONObject("host").getJSONObject("capabilities")
                binaryInput = capabilities.optBoolean("binaryWebSocketInput")
                namesPads = capabilities.optBoolean("gamepadExtended")
                asksRoute = capabilities.optBoolean("route")
                val offered = codecs.filter { codec ->
                    val list = capabilities.optJSONArray("codecs") ?: return@filter codec == "h264"
                    (0 until list.length()).any { list.getString(it) == codec }
                }
                webSocket.send(JSONObject().put("type", "udp-start")
                    .put("codecs", JSONArray(offered)).put("audio", true).toString())
                post { listener.onStatus("Starting video") }
            }
            "udp-ready" -> {
                if (receiver != null || ended) return
                token = java.lang.Long.parseUnsignedLong(message.getString("token"), 16)
                val address = InetSocketAddress(InetAddress.getByName(message.getString("address")), message.getInt("port"))
                val codec = message.getString("codec")
                receiver = Thread({ stream(address, codec) }, "nanoctl-receive").apply { start() }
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
                end(if (reason == "replaced") "Another device is using this PC" else "The PC ended the session ($reason)", false)
            }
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
                decoder = VideoDecoder(codec, surface) {
                    Log.w(TAG, "decoder: $it")
                    decoderFault = true
                }
                audio = AudioPlayer()
                receiveLoop(udp, codec, decoder!!, audio!!)
            }
        } catch (error: Exception) {
            if (!ended) {
                Log.w(TAG, "stream", error)
                end("The stream stopped: ${error.message}", true)
            }
        } finally {
            connected = false
            decoder?.stop()
            audio?.stop()
        }
    }

    private fun receiveLoop(udp: DatagramSocket, codec: String, decoder: VideoDecoder, audio: AudioPlayer) {
        var shown = false
        val frames = FrameAssembler(
            onFrame = { parts, isKey ->
                decoder.decode(parts, isKey)
                if (!shown) {
                    shown = true
                    post { listener.onStreaming() }
                }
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
        var data = ByteArray(PACKET)
        udp.soTimeout = 4
        while (!ended) {
            val packet = DatagramPacket(data, data.size)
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
                            // The PC sends no sound until it is asked to.
                            sendReliable(byteArrayOf(9, 1))
                            sender.scheduleAtFixedRate(::keepPads, 50, 50, TimeUnit.MILLISECONDS)
                            if (asksRoute) sender.scheduleAtFixedRate({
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
                        }
                    }
                    Wire.VIDEO -> {
                        heard = now
                        bytes += length
                        frames.receive(data, Wire.HEADER, body, now)
                        // The frame keeps this array until it is decoded.
                        data = ByteArray(PACKET)
                    }
                    Wire.AUDIO -> {
                        heard = now
                        bytes += length
                        if (body > 8) {
                            val sequence = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN).getInt(Wire.HEADER)
                            audio.receive(sequence, data.copyOfRange(Wire.HEADER + 8, length))
                        }
                    }
                }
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
                val sound = audio.takeStats()
                decoder.takeTimes { times ->
                    val text = "%s · %s · %.0f fps · %.1f Mbps\n%.0f ms network · %.0f ms decode (max %.0f) · %s · lost %d"
                        .format(codec, decoder.size, times.frames / seconds, mbps, rttMs, times.averageMs, times.maxMs, route, lost)
                    Log.i(TAG, "${text.replace('\n', ' ')} · skipped ${times.skipped} · $sound" +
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
            val plugged = next.keys != pads.keys
            pads = next
            if (!connected) return@execute
            if (plugged) sendFull() else sendSparse()
            padRetry?.cancel(false)
            // One lost packet must not swallow a button press.
            padRetry = sender.schedule({ sendSparse() }, 5, TimeUnit.MILLISECONDS)
        }
    }

    private fun sendSparse() {
        if (pads.isNotEmpty()) send(Wire.INPUT, Pad.sparse(padSequence++, pads))
    }

    private fun sendFull() {
        lastFullAt = now()
        if (namesPads) pads.filter { (slot, pad) -> named[slot] != pad.kind }.forEach { (slot, pad) ->
            named[slot] = pad.kind
            sendReliable(Pad.arrival(slot, pad.kind))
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

    private fun end(reason: String, retry: Boolean) {
        if (ended) return
        ended = true
        Log.i(TAG, "ended: $reason")
        main.post { if (!released) listener.onEnded(reason, retry) }
    }

    private var released = false

    private fun post(block: () -> Unit) {
        main.post { if (!released) block() }
    }

    /** Main thread. The surface is free when this returns. */
    fun stop() {
        released = true
        ended = true
        webSocket?.send("""{"type":"end"}""")
        webSocket?.close(1000, null)
        receiver?.join(4_000)
        sender.shutdownNow()
    }

    companion object {
        private const val TAG = "nanoctl"
        const val PORT = 7337
        private const val PACKET = 1_500
        private const val MAX_KBPS = 30_000
        private val client = OkHttpClient.Builder().connectTimeout(8, TimeUnit.SECONDS)
            .readTimeout(0, TimeUnit.SECONDS).pingInterval(10, TimeUnit.SECONDS).build()

        private fun now() = System.nanoTime() / 1_000_000
    }
}
