package ai.nanoctl.tv

/**
 * Gives each frame its own screen refresh. Frames arrive unevenly, so showing each one at once puts two in
 * one refresh and none in the next. A frame waits at most one refresh.
 */
class FramePacer {
    private val gaps = LongArray(9)
    private var gapCount = 0
    private var periodNs = 0L
    private var vsyncNs = 0L
    private var lastTargetNs = Long.MIN_VALUE

    fun onVsync(timeNs: Long) {
        if (vsyncNs != 0L && timeNs > vsyncNs) {
            gaps[gapCount++ % gaps.size] = timeNs - vsyncNs
            val known = minOf(gapCount, gaps.size)
            // The median ignores a missed callback and still follows a new display rate.
            periodNs = gaps.copyOf(known).apply { sort() }[known / 2]
        }
        vsyncNs = timeNs
    }

    /** When to show a frame that is ready now, or null to skip it because newer ones are piling up. */
    fun target(nowNs: Long): Long? {
        if (periodNs == 0L) return nowNs
        val next = vsyncNs + (Math.floorDiv(nowNs + MARGIN_NS - vsyncNs, periodNs) + 1) * periodNs
        var target = next
        // Vsync times drift slightly, so compare against the middle of a refresh.
        if (lastTargetNs != Long.MIN_VALUE && lastTargetNs > next - periodNs / 2) {
            if (lastTargetNs > next + periodNs / 2) return null
            target = next + periodNs
        }
        lastTargetNs = target
        // Android shows a frame at the first refresh after its time. Stay clear of the boundary.
        return target + periodNs / 4
    }

    private companion object {
        /** A frame needs this long to reach the screen's queue. */
        const val MARGIN_NS = 2_000_000L
    }
}
