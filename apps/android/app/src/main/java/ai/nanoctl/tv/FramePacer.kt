package ai.nanoctl.tv

/**
 * Gives each frame its own screen refresh. Frames arrive unevenly, so showing each one at once puts two in
 * one refresh and none in the next. Keep the second slot replaceable until the first refresh.
 */
class FramePacer(private val release: (Int, Long?) -> Unit) {
    var staleOutputs = 0
        private set
    private var newestUs = Long.MIN_VALUE
    private var pendingIndex = -1
    private var pendingTargetNs = 0L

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
        if (pendingIndex >= 0 && timeNs >= lastTargetNs - periodNs * 3 / 2) flush()
    }

    fun offer(index: Int, nowNs: Long, presentationUs: Long) {
        // A late decoder callback must never replace a newer pending picture.
        if (presentationUs <= newestUs) {
            staleOutputs++
            return release(index, null)
        }
        newestUs = presentationUs
        if (periodNs == 0L) return release(index, nowNs)
        val next = vsyncNs + (Math.floorDiv(nowNs + MARGIN_NS - vsyncNs, periodNs) + 1) * periodNs
        // Vsync times drift slightly, so compare against the middle of a refresh.
        if (lastTargetNs > next + periodNs / 2) {
            // Both slots are taken. Replace only the picture we still own.
            if (pendingIndex < 0) return release(index, null)
            release(pendingIndex, null)
            pendingIndex = index
            return
        }
        // The deadline can pass before the vsync callback runs.
        if (pendingIndex >= 0) flush()
        // Stay clear of Android's refresh boundary.
        val time = next + periodNs / 4
        if (lastTargetNs > next - periodNs / 2) {
            lastTargetNs = next + periodNs
            pendingIndex = index
            pendingTargetNs = time + periodNs
        } else {
            lastTargetNs = next
            release(index, time)
        }
    }

    private fun flush() {
        release(pendingIndex, pendingTargetNs)
        pendingIndex = -1
    }

    private companion object {
        /** A frame needs this long to reach the screen's queue. */
        const val MARGIN_NS = 2_000_000L
    }
}
