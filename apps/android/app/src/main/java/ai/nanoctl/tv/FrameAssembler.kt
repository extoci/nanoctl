package ai.nanoctl.tv

import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue

/** Only the decoder returns buffers, after copying a complete frame into MediaCodec. */
class VideoPackets {
    private val free = ArrayBlockingQueue<ByteArray>(256)

    fun acquire() = free.poll() ?: ByteArray(PACKET)

    fun recycle(parts: List<Slice>) {
        for (part in parts) {
            // Reconstructed FEC rows have a different size.
            if (part.data.size == PACKET && !free.offer(part.data)) break
        }
    }

    private companion object {
        const val PACKET = 1_500
    }
}

/** A piece of a received datagram. */
class Slice(val data: ByteArray, val offset: Int, val length: Int)

/**
 * Turns video datagrams into complete frames in decode order. Missing pieces
 * are requested again. A gap that stays open needs a new keyframe, because
 * every later frame builds on the lost one. Runs on one thread.
 */
class FrameAssembler(
    private val onFrame: (List<Slice>, isKey: Boolean) -> Unit,
    private val requestRepair: (sequence: Int, missing: List<Int>) -> Unit,
    private val requestKeyframe: () -> Unit,
) {
    private class Frame(val isKey: Boolean, count: Int, val firstSeen: Long) {
        val parts = arrayOfNulls<Slice>(count)
        var parity: VideoFec? = null
        fun recover() {
            if (parity?.recover(parts, parts.size - received) == true) received = parts.size
        }
        var received = 0
        var highest = 0
        var lastSeen = firstSeen
        var retryAt = 0L
        var attempts = 0
        val isComplete get() = received == parts.size
    }

    private val frames = HashMap<Int, Frame>()
    private var expected: Int? = null
    private var newest: Int? = null
    private var waitingForKey = true
    private var keyframeRequestedAt = Long.MIN_VALUE / 2
    private var gapSince = 0L
    private var gapSequence: Int? = null
    private var gapRetryAt = 0L
    var rttMs = 80.0
    var received = 0
        private set
    var lost = 0
        private set

    fun takeStats(): Pair<Int, Int> = (received to lost).also { received = 0; lost = 0 }

    fun parity(data: ByteArray, start: Int, length: Int, now: Long) {
        if (length !in 13..1172) return
        val header = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN)
        val sequence = header.getInt(start)
        if (expected?.let { sequence - it < 0 } == true) return
        val flags = data[start + 4].toInt()
        val row = header.getShort(start + 5).toInt() and 65535
        val count = header.getShort(start + 7).toInt() and 65535
        val total = data[start + 9].toInt()
        if (flags !in 16..17 || count !in 2..239 || total !in 1..16 || row >= total) return
        val key = flags and KEY != 0
        val frame = frames.getOrPut(sequence) { Frame(key, count, now) }
        if (frame.isComplete || frame.parts.size != count || frame.isKey != key) return
        val fec = frame.parity ?: VideoFec(total, length - 10).also { frame.parity = it }
        fec.add(row, total, data, start + 10, length - 10)
        frame.recover()
        if (frame.isComplete) deliver()
        maintain(now)
    }

    /** `data` is kept until the frame is decoded. */
    fun receive(data: ByteArray, start: Int, length: Int, now: Long) {
        val end = start + length
        if (length < 5) return
        val header = ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN)
        val sequence = header.getInt(start)
        val flags = data[start + 4].toInt()
        if (flags and 0xf0 != 0) return
        var at = start + 5
        var part = 0
        var count = 1
        if (flags and FRAGMENT != 0) {
            if (end < at + 4) return
            part = header.getShort(at).toInt() and 0xffff
            count = header.getShort(at + 2).toInt() and 0xffff
            at += 4
            if (part >= count) return
        }
        if (flags and TIMESTAMP != 0) at += 8
        if (at > end) return
        if (flags and HEARTBEAT != 0) {
            // Names the next frame, so it can reveal a lost last frame.
            newest = newest?.let { if (sequence - it > 0) sequence else it } ?: sequence
            return maintain(now)
        }
        if (at == end) return
        newest = newest?.let { if (sequence - it >= 0) sequence + 1 else it } ?: (sequence + 1)
        val isKey = flags and KEY != 0
        expected?.let { if (sequence - it < 0) return maintain(now) }
        val frame = frames.getOrPut(sequence) { Frame(isKey, count, now) }
        if (frame.parts.size != count || frame.isKey != isKey) return
        frame.lastSeen = now
        frame.highest = maxOf(frame.highest, part)
        if (frame.parts[part] == null) {
            frame.parts[part] = Slice(data, at, end - at)
            frame.received++
            frame.recover()
        }
        if (frame.isComplete) deliver()
        maintain(now)
    }

    private fun deliver() {
        // A complete newer keyframe replaces everything before it.
        val current = expected
        val key = frames.entries
            .filter { it.value.isKey && it.value.isComplete && (waitingForKey || current == null || it.key - current > 0) }
            .maxWithOrNull { a, b -> a.key.compareTo(b.key) }
        if (key != null && (waitingForKey || current == null || key.key != current)) {
            expected = key.key
            waitingForKey = false
            frames.keys.removeAll { it - key.key < 0 }
        }
        if (waitingForKey) return
        while (true) {
            val next = expected ?: return
            val frame = frames[next] ?: return
            if (!frame.isComplete) return
            frames.remove(next)
            expected = next + 1
            received++
            onFrame(frame.parts.map { it!! }, frame.isKey)
        }
    }

    /** Requests repairs and gives up on old gaps. Call every few milliseconds. */
    fun maintain(now: Long) {
        for ((sequence, frame) in frames) {
            if (frame.isComplete) continue
            // Reordering is common, so wait briefly before asking again.
            val tailDue = now - frame.lastSeen >= REORDER_MS
            val holeDue = frame.highest + 1 - frame.received >= 3 && now - frame.firstSeen >= REORDER_MS
            if ((!tailDue && !holeDue) || now < frame.retryAt) continue
            val limit = if (tailDue) frame.parts.size else frame.highest
            val missing = (0 until limit).filter { frame.parts[it] == null }.take(256)
            if (missing.isEmpty()) continue
            frame.attempts++
            frame.retryAt = now + retryMs(frame.attempts)
            requestRepair(sequence, missing)
        }
        if (waitingForKey) {
            frames.entries.removeAll { now - it.value.firstSeen > KEY_GIVE_UP_MS }
            val arriving = frames.values.any { it.isKey && now - it.lastSeen < 300 }
            if (!arriving) askForKeyframe(now)
            return
        }
        val next = expected ?: return
        if ((newest ?: next) - next <= 0) {
            gapSequence = null
            return
        }
        if (gapSequence != next) {
            gapSequence = next
            gapSince = now
            gapRetryAt = now + REORDER_MS
        }
        if (frames[next] == null && now >= gapRetryAt) {
            gapRetryAt = now + retryMs(1)
            requestRepair(next, emptyList())
        }
        val patience = if (frames[next]?.isKey == true) KEY_GIVE_UP_MS else GIVE_UP_MS
        if (now - gapSince >= patience) {
            lost++
            reset(now)
        }
    }

    /** Starts again from the next keyframe, for example after a decoder error. */
    fun reset(now: Long) {
        waitingForKey = true
        gapSequence = null
        askForKeyframe(now)
    }

    private fun askForKeyframe(now: Long) {
        if (now - keyframeRequestedAt < 400) return
        keyframeRequestedAt = now
        requestKeyframe()
    }

    private fun retryMs(attempts: Int): Long =
        ((rttMs + rttMs.coerceIn(8.0, 20.0)) * (1 shl minOf(attempts - 1, 2))).toLong().coerceAtLeast(15)

    companion object {
        const val KEY = 1
        const val FRAGMENT = 2
        const val TIMESTAMP = 4
        const val HEARTBEAT = 8
        const val REORDER_MS = 8L
        const val GIVE_UP_MS = 400L
        const val KEY_GIVE_UP_MS = 1_200L
    }
}
