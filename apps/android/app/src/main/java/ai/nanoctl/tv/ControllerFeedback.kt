package ai.nanoctl.tv

import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.roundToInt
import kotlin.math.sqrt

data class Rumble(val slot: Int, val amplitude: Int, val durationMs: Long)

/** Reject stale duplicates independently for each controller and feedback stream. */
class ControllerFeedback {
    private val last = arrayOfNulls<Int>(8)

    private val peak = IntArray(4)
    private val sent = LongArray(4) { Long.MIN_VALUE / 2 }

    fun receive(data: ByteArray, length: Int, now: Long = System.nanoTime() / 1_000_000): Rumble? {
        val start = Wire.HEADER
        if (length <= start + 8 || length > data.size) return null
        val input = ByteBuffer.wrap(data, start, length - start).order(ByteOrder.LITTLE_ENDIAN)
        fun byte() = input.get().toInt() and 255
        fun short() = input.short.toInt() and 65535
        fun accept(lane: Int, sequence: Int): Boolean {
            last[lane]?.let { if (sequence - it <= 0) return false }
            last[lane] = sequence
            return true
        }
        return when (data[0].toInt() and 63) {
            Wire.FEEDBACK -> {
                val sequence = input.int
                if (length != start + 14 || byte() != 19 || byte() != 1) return null
                val slot = byte()
                if (slot > 3 || byte() != 6 || !accept(slot, sequence)) return null
                val strength = maxOf(short(), short())
                val duration = short()
                Rumble(slot, (strength + 256) / 257, if (duration == 0) 750L else duration.toLong())
            }
            Wire.HAPTICS -> {
                val slot = byte()
                val sequence = input.int
                val hz = short()
                val flags = byte()
                // Android exposes one amplitude here. Never send speaker audio to the motors.
                val width = if (flags == 1) 2 else 1
                val size = input.remaining()
                if (slot > 3 || hz == 0 || flags > 1 || size > 1024 || size % (2 * width) != 0 ||
                    !accept(slot + 4, sequence)) return null
                var energy = 0.0
                while (input.hasRemaining()) {
                    val sample = if (width == 2) input.short / 32768.0 else input.get() / 128.0
                    energy += sample * sample
                }
                // Keep brief impacts, but don't call the Android vibrator at the 100 Hz packet rate.
                val amplitude = (sqrt(2 * energy * width / size) * 255).roundToInt().coerceAtMost(255)
                peak[slot] = maxOf(peak[slot], amplitude)
                if (now - sent[slot] < 20) return null
                sent[slot] = now
                Rumble(slot, peak[slot], 60).also { peak[slot] = 0 }
            }
            else -> null
        }
    }
}
