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
        val pacer = FramePacer()
        val arrivals = (0 until 3_600).map {
            (it * 1e9 / 60 + (phaseMs + random.nextDouble() * jitterMs) * 1e6).toLong() + 20 * displayNs
        }.sorted()
        class Frame(val readyNs: Long, val showNs: Long)
        val frames = ArrayList<Frame>()
        var vsync = 0L
        for (now in arrivals) {
            while (vsync <= now) { pacer.onVsync(vsync); vsync += displayNs }
            val target = if (paced) pacer.target(now) ?: continue else now
            assertTrue("waits ${(target - now) / 1e6} ms", target - now <= displayNs * 9 / 4 + 2_000_000)
            frames += Frame(now, target)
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

    @Test fun followsANewDisplayRate() {
        val pacer = FramePacer()
        var now = 0L
        repeat(20) { pacer.onVsync(now); now += period }
        repeat(20) { pacer.onVsync(now); now += 20_000_000 }
        val last = now - 20_000_000
        assertEquals(last + 25_000_000, pacer.target(last + 1_000_000))
        assertEquals(last + 45_000_000, pacer.target(last + 1_100_000))
        assertEquals(null, pacer.target(last + 1_200_000))
    }

    @Test fun showsFramesAtOnceBeforeTheFirstRefresh() = assertEquals(5L, FramePacer().target(5))
}
