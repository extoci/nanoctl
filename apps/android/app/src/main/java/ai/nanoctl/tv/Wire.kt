package ai.nanoctl.tv

import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Datagram framing of `crates/nanoctl-agent/src/udp_transport.rs`. */
object Wire {
    const val HEADER = 10
    const val HELLO = 0x01
    const val HELLO_ACK = 0x02
    const val PING = 0x03
    const val PONG = 0x04
    const val VIDEO = 0x10
    const val AUDIO = 0x11
    const val VIDEO_FEC = 0x12
    const val RTT_REPORT = 0x25
    const val VIDEO_PROGRESS = 0x27
    const val INPUT = 0x20
    const val KEYFRAME_REQUEST = 0x21
    const val LINK_STATS = 0x22
    const val FEEDBACK = 0x23
    const val HAPTICS = 0x26
    const val VIDEO_REPAIR = 0x24
    private const val VERSION = 1

    fun packet(kind: Int, token: Long, payload: ByteArray = ByteArray(0)): ByteArray =
        buffer(HEADER + payload.size)
            .put((VERSION shl 6 or kind).toByte()).put(if (kind == HELLO) 0x05 else 0).putLong(token).put(payload).array()

    /** The packet kind, or null when the packet is not from this session. */
    fun kind(data: ByteArray, length: Int, token: Long): Int? {
        if (length < HEADER) return null
        val first = data[0].toInt() and 0xff
        if (first shr 6 != VERSION) return null
        if (ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN).getLong(2) != token) return null
        return first and 0x3f
    }

    fun repair(sequence: Int, missing: List<Int>): ByteArray {
        val out = buffer(4 + missing.size * 2).putInt(sequence)
        missing.forEach { out.putShort(it.toShort()) }
        return out.array()
    }

    fun linkStats(received: Int, lost: Int, rttMs: Int): ByteArray =
        buffer(10).putInt(received).putInt(lost).putShort(rttMs.coerceIn(0, 65535).toShort()).array()

    fun long(value: Long): ByteArray = buffer(8).putLong(value).array()

    fun buffer(size: Int): ByteBuffer = ByteBuffer.allocate(size).order(ByteOrder.LITTLE_ENDIAN)
}

/** One controller in XInput terms: positive Y is up. */
data class Pad(
    val buttons: Int = 0,
    val leftTrigger: Int = 0,
    val rightTrigger: Int = 0,
    val leftX: Int = 0,
    val leftY: Int = 0,
    val rightX: Int = 0,
    val rightY: Int = 0,
    val kind: Int = XBOX,
    val rumble: Boolean = false,
    val leftTriggerClick: Boolean = false,
    val rightTriggerClick: Boolean = false,
    val touchpadClick: Boolean = false,
) {
    companion object {
        const val XBOX = 1
        const val DUALSHOCK_4 = 2
        const val DUALSENSE = 3

        /** Input kind 15: tells the PC which controller to imitate. */
        fun arrival(slot: Int, kind: Int, rumble: Boolean = false): ByteArray =
            byteArrayOf(15, slot.toByte(), kind.toByte(), 0, if (rumble) 1 else 0,
                if (rumble && kind == DUALSENSE) 1 else 0)

        /** Input kind 2: the complete state of every slot. */
        fun full(sequence: Int, pads: Map<Int, Pad>): ByteArray {
            val out = Wire.buffer(3 + pads.size * 13)
            out.put(2).put(sequence.toByte()).put(mask(pads))
            for ((_, pad) in pads.toSortedMap()) {
                out.putShort(pad.buttons.toShort()).put(pad.leftTrigger.toByte()).put(pad.rightTrigger.toByte())
                pad.axes().forEach { out.putShort(it.toShort()) }
                out.put(pad.playStationFlags().toByte())
            }
            return out.array()
        }

        /** Input kind 12: the same state without its zero fields. */
        fun sparse(sequence: Int, pads: Map<Int, Pad>): ByteArray {
            val out = Wire.buffer(3 + pads.size * 16)
            out.put(12).put(sequence.toByte()).put(mask(pads))
            for ((_, pad) in pads.toSortedMap()) {
                val at = out.position()
                var fields = 0
                out.put(0)
                if (pad.buttons != 0) {
                    fields = fields or 1
                    var rest = pad.buttons
                    while (rest >= 0x80) {
                        out.put((rest and 0x7f or 0x80).toByte())
                        rest = rest ushr 7
                    }
                    out.put(rest.toByte())
                }
                if (pad.leftTrigger != 0) { fields = fields or 2; out.put(pad.leftTrigger.toByte()) }
                if (pad.rightTrigger != 0) { fields = fields or 4; out.put(pad.rightTrigger.toByte()) }
                pad.axes().forEachIndexed { index, value ->
                    if (value != 0) { fields = fields or (8 shl index); out.putShort(value.toShort()) }
                }
                val flags = pad.playStationFlags()
                if (flags != 0) { fields = fields or 0x80; out.put(flags.toByte()) }
                out.put(at, fields.toByte())
            }
            return out.array().copyOf(out.position())
        }

        private fun mask(pads: Map<Int, Pad>) = pads.keys.fold(0) { mask, slot -> mask or (1 shl slot) }.toByte()
    }

    fun samePresses(other: Pad?): Boolean = other != null && buttons == other.buttons &&
        playStationFlags() == other.playStationFlags()

    private fun playStationFlags(): Int =
        if (kind == XBOX) 0
        else 1 or (if (leftTriggerClick) 2 else 0) or (if (rightTriggerClick) 4 else 0) or (if (touchpadClick) 8 else 0)

    private fun axes() = intArrayOf(leftX, leftY, rightX, rightY)
}

/** Only acknowledge contiguous groups of five full fragments of the opening keyframe. */
class VideoProgress {
    private var frame: Pair<Int, Int>? = null
    private var confirmed = 0
    private var received = 0

    fun receipt(data: ByteArray, length: Int): ByteArray? {
        val offset = Wire.HEADER
        if (length < offset + 9 || data[1].toInt() and 2 == 0) return null
        val flags = data[offset + 4].toInt()
        if (flags != 3 && flags != 7) return null
        if (length != offset + 1160 + (if (flags == 7) 17 else 9)) return null
        val input = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN)
        val seq = input.getInt(offset)
        val part = input.getShort(offset + 5).toInt() and 65535
        val total = input.getShort(offset + 7).toInt() and 65535
        val bit = part - confirmed
        if (bit !in 0..31 || part + 1 >= total) return null
        if (frame == null) frame = seq to total
        if (frame?.first != seq || frame?.second != total) return null
        received = received or (1 shl bit)
        val count = received.inv().countTrailingZeroBits() / 5 * 5
        if (count == 0) return null
        received = received ushr count
        confirmed += count
        return Wire.buffer(6).putInt(seq).putShort(confirmed.toShort()).array()
    }
}
