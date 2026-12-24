package ai.nanoctl.tv

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Process
import android.util.Log
import java.nio.ByteBuffer
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

/** Plays 20 ms Opus packets with a short, bounded delay. */
class AudioPlayer {
    private val packets = ArrayBlockingQueue<ByteArray>(6)
    private var last: Int? = null
    @Volatile private var stopped = false
    private val arrived = AtomicInteger()
    private val dropped = AtomicInteger()
    private val played = AtomicInteger()
    private val thread = Thread(::run, "nanoctl-audio").apply { start() }

    /** For the log: packets that arrived, were skipped, and were played. */
    fun takeStats() = "audio ${arrived.getAndSet(0)}/${dropped.getAndSet(0)}/${played.getAndSet(0)}"

    fun receive(sequence: Int, opus: ByteArray) {
        last?.let { if (sequence - it <= 0 && it - sequence < 1_000) return }
        last = sequence
        arrived.incrementAndGet()
        if (packets.offer(opus)) return
        // Late sound is worse than one short skip.
        while (packets.size > RESERVE) if (packets.poll() != null) dropped.incrementAndGet()
        packets.offer(opus)
    }

    fun stop() {
        stopped = true
        thread.interrupt()
        thread.join(1_000)
    }

    private fun run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
        try {
            play()
        } catch (_: InterruptedException) {
        } catch (error: Exception) {
            // The game stays playable without sound.
            Log.w(TAG, "audio stopped", error)
        }
    }

    private fun play() {
        val decoder = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
        val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, RATE, 2)
        val head = Wire.buffer(19).put("OpusHead".toByteArray()).put(1).put(2).putShort(0).putInt(RATE)
            .putShort(0).put(0).array()
        format.setByteBuffer("csd-0", ByteBuffer.wrap(head))
        format.setByteBuffer("csd-1", ByteBuffer.wrap(Wire.long(0)))
        format.setByteBuffer("csd-2", ByteBuffer.wrap(Wire.long(80_000_000)))
        val layout = AudioFormat.Builder().setSampleRate(RATE).setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO).build()
        val minimum = AudioTrack.getMinBufferSize(RATE, AudioFormat.CHANNEL_OUT_STEREO, AudioFormat.ENCODING_PCM_16BIT)
        val track = AudioTrack.Builder()
            .setAudioAttributes(AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_GAME)
                .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE).build())
            .setAudioFormat(layout)
            .setBufferSizeInBytes(maxOf(minimum, PACKET_BYTES * 3))
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .build()
        try {
            decoder.configure(format, null, null, 0)
            decoder.start()
            // Android's default buffer alone can delay sound by over 100 ms.
            // Start short and grow only on a TV box that cannot keep up.
            var buffered = 3
            track.setBufferSizeInFrames(FRAMES * buffered)
            track.play()
            val info = MediaCodec.BufferInfo()
            var starved = true
            var underruns = 0
            while (!stopped) {
                val packet = packets.poll(200, TimeUnit.MILLISECONDS)
                if (packet == null) {
                    starved = true
                    continue
                }
                val gap = track.underrunCount != underruns
                if (starved || gap) {
                    if (gap && !starved && buffered < 6) track.setBufferSizeInFrames(FRAMES * ++buffered)
                    // Lead with silence, or every slightly late packet crackles.
                    // Waiting instead would make the queue overflow.
                    val lead = ByteBuffer.allocateDirect(PACKET_BYTES * (buffered - 1))
                    track.write(lead, lead.capacity(), AudioTrack.WRITE_BLOCKING)
                    underruns = track.underrunCount
                    starved = false
                }
                val input = decoder.dequeueInputBuffer(20_000)
                if (input >= 0) {
                    decoder.getInputBuffer(input)!!.put(packet)
                    decoder.queueInputBuffer(input, 0, packet.size, System.nanoTime() / 1000, 0)
                }
                var output = decoder.dequeueOutputBuffer(info, 5_000)
                while (output != MediaCodec.INFO_TRY_AGAIN_LATER) {
                    if (output >= 0) {
                        val pcm = decoder.getOutputBuffer(output)!!
                        track.write(pcm, info.size, AudioTrack.WRITE_BLOCKING)
                        played.incrementAndGet()
                        decoder.releaseOutputBuffer(output, false)
                    }
                    output = decoder.dequeueOutputBuffer(info, 0)
                }
            }
        } finally {
            track.release()
            decoder.release()
        }
    }

    private companion object {
        const val TAG = "nanoctl"
        const val RATE = 48_000
        const val RESERVE = 1
        const val FRAMES = RATE / 50
        const val PACKET_BYTES = FRAMES * 4
    }
}
