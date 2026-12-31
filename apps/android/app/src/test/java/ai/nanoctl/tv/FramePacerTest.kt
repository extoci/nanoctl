package ai.nanoctl.tv

import java.util.Random
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class FramePacerTest {
    private val period = 16_683_333L

    /** Models Android's queue: at each refresh it shows the newest frame that is due. Returns the uneven share. */
    private fun uneven(paced: Boolean, jitterMs: Double, phaseMs: Double, displayNs: Long = period): Double {
        val random = Random(7)
        val arrivals = (0 until 3_600).map {
            (it * 1e9 / 60 + (phaseMs + random.nextDouble() * jitterMs) * 1e6).toLong() + 20 * displayNs
        }.sorted()
        data class Frame(val readyNs: Long, val showNs: Long)
        val frames = ArrayList<Frame>()
        val pacer = FramePacer { index, target ->
            if (target != null) frames += Frame(arrivals[index], target)
        }
        var vsync = 0L
        for ((index, now) in arrivals.withIndex()) {
            while (vsync <= now) { pacer.onVsync(vsync); vsync += displayNs }
            if (paced) pacer.offer(index, now, index.toLong()) else frames += Frame(now, now)
        }
        repeat(2) { pacer.onVsync(vsync); vsync += displayNs }
        for ((now, target) in frames) {
            assertTrue("waits ${(target - now) / 1e6} ms", target - now <= displayNs * 9 / 4 + 2_000_000)
        }
        val shown = ArrayList<Long>()
        var next = 0
        var refresh = 0L
        while (next < frames.size) {
            val at = refresh * displayNs
            var latest = -1
            while (next < frames.size && frames[next].readyNs <= at && frames[next].showNs <= at + displayNs) latest = next++
            if (latest >= 0) shown += refresh
            refresh++
        }
        val gaps = shown.zipWithNext { a, b -> b - a }
        return gaps.count { it != 1L }.toDouble() / gaps.size
    }

    @Test fun jitteryFramesReachTheScreenEvenly() {
        var before = 0.0
        for (phase in 0..16 step 2) {
            before += uneven(paced = false, jitterMs = 8.0, phaseMs = phase.toDouble()) / 9
            val after = uneven(paced = true, jitterMs = 8.0, phaseMs = phase.toDouble())
            assertTrue("phase $phase: $after", after < 0.01)
        }
        assertTrue("the old way was $before", before > 0.08)
    }

    /** A 60 fps stream slowly slides past a 59.94 Hz screen, so two frames regularly share a refresh. */
    @Test fun oneUnevenPairDoesNotDelayTheRestOfTheStream() {
        for (jitterMs in listOf(0.0, 2.0, 5.0)) {
            val random = Random(11)
            val waits = ArrayList<Long>()
            var skipped = 0
            var now = 0L
            val pacer = FramePacer { _, target -> if (target == null) skipped++ else waits += target - now }
            var vsync = 0L
            val frames = 60 * 120
            for (frame in 0 until frames) {
                now = (frame * 1e9 / 60 + random.nextDouble() * jitterMs * 1e6).toLong() + 20 * period
                while (vsync <= now) { pacer.onVsync(vsync); vsync += period }
                pacer.offer(frame, now, frame.toLong())
            }
            // Half a refresh plus the safety margin is the least possible. Staying behind costs 24 ms or more.
            val average = pacer.takeWaitMs()
            assertTrue("jitter $jitterMs waits $average ms", average < 17)
            // The screen shows 7,193 refreshes for these 7,200 frames, so about 7 have to go.
            assertTrue("jitter $jitterMs skips $skipped", skipped <= 20)
        }
    }

    @Test fun followsANewDisplayRate() {
        val targets = mutableListOf<Long?>()
        val pacer = FramePacer { _, target -> targets.add(target) }
        var now = 0L
        repeat(20) { pacer.onVsync(now); now += period }
        repeat(20) { pacer.onVsync(now); now += 20_000_000 }
        val last = now - 20_000_000
        pacer.offer(1, last + 1_000_000, 1)
        pacer.offer(2, last + 1_100_000, 2)
        pacer.onVsync(now)
        assertEquals(listOf(last + 25_000_000, last + 45_000_000), targets)
    }

    @Test fun showsFramesAtOnceBeforeTheFirstRefresh() {
        val targets = mutableListOf<Long?>()
        FramePacer { _, target -> targets.add(target) }.offer(1, 5, 1)
        assertEquals(listOf(5L), targets)
    }

    @Test fun delayedBurstKeepsTheNewestPictureForTheSecondRefresh() {
        val shown = mutableListOf<Int>()
        val dropped = mutableListOf<Int>()
        val pacer = FramePacer { index, target ->
            if (target == null) dropped.add(index) else shown.add(index)
        }
        pacer.onVsync(period)
        pacer.onVsync(2 * period)
        for (frame in 1..4) pacer.offer(frame, 2 * period + frame * 1_000_000L, frame.toLong())
        pacer.onVsync(3 * period)
        assertEquals(listOf(1, 4), shown)
        assertEquals(listOf(2, 3), dropped)
    }

    @Test fun lateOutputCannotReplaceANewerPictureOrReplayAfterRefresh() {
        val shown = mutableListOf<Int>()
        val dropped = mutableListOf<Int>()
        val pacer = FramePacer { index, target ->
            if (target == null) dropped.add(index) else shown.add(index)
        }
        pacer.onVsync(period)
        pacer.onVsync(2 * period)
        pacer.offer(7, 2 * period + 1, 100)
        pacer.offer(3, 2 * period + 2, 103)
        pacer.offer(5, 2 * period + 3, 101)
        pacer.onVsync(3 * period)
        pacer.onVsync(4 * period)
        pacer.offer(1, 4 * period + 1, 102)
        pacer.offer(7, 4 * period + 2, 104)
        assertEquals(listOf(7, 3, 7), shown)
        assertEquals(listOf(5, 1), dropped)
    }
}
