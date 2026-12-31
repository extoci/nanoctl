package ai.nanoctl.tv

import android.view.KeyEvent
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class WireTest {
    private fun hex(data: ByteArray) = data.joinToString("") { "%02x".format(it) }

    @Test fun headerCarriesVersionKindAndToken() {
        val packet = Wire.packet(Wire.PING, 0x0102030405060708, byteArrayOf(9))
        assertEquals("4300080706050403020109", hex(packet))
        assertEquals(Wire.PING, Wire.kind(packet, packet.size, 0x0102030405060708))
        assertNull(Wire.kind(packet, packet.size, 1))
        assertNull(Wire.kind(packet, 9, 0x0102030405060708))
    }

    @Test fun gamepadReportsMatchTheHost() {
        val pads = mapOf(0 to Pad(buttons = 0x1001, rightTrigger = 255, leftX = -32767, rightY = 256))
        assertEquals("0205010110" + "00ff" + "0180" + "0000" + "0000" + "0001" + "00", hex(Pad.full(5, pads)))
        assertEquals("0c0601" + "4d" + "8120" + "ff" + "0180" + "0001", hex(Pad.sparse(6, pads)))
        assertEquals("0c0701" + "00", hex(Pad.sparse(7, mapOf(0 to Pad()))))
        assertEquals("020000", hex(Pad.full(0, emptyMap())))
    }

    @Test fun playStationReportsCarryTheirFlags() {
        val pads = mapOf(1 to Pad(buttons = 0x4000, kind = Pad.DUALSENSE, rightTriggerClick = true, touchpadClick = true))
        assertEquals("0f0103000000", hex(Pad.arrival(1, Pad.DUALSENSE)))
        assertEquals("0200020040" + "0000" + "0000000000000000" + "0d", hex(Pad.full(0, pads)))
        assertEquals("0c0102" + "81" + "808001" + "0d", hex(Pad.sparse(1, pads)))
    }

    @Test fun shareAndCrossWorkWithBothSonyLayouts() {
        for (raw in listOf(false, true)) {
            val share = if (raw) KeyEvent.KEYCODE_BUTTON_L2 else KeyEvent.KEYCODE_BUTTON_SELECT
            val cross = if (raw) KeyEvent.KEYCODE_BUTTON_B else KeyEvent.KEYCODE_BUTTON_A
            assertEquals(KeyEvent.KEYCODE_BUTTON_SELECT, Gamepads.mappedKey(share, raw))
            assertEquals(KeyEvent.KEYCODE_DPAD_CENTER, Gamepads.navigationKey(Gamepads.mappedKey(cross, raw)))
        }
        assertEquals(KeyEvent.KEYCODE_BUTTON_THUMBL, Gamepads.mappedKey(KeyEvent.KEYCODE_BUTTON_SELECT, true))
    }

    @Test fun anUnmappedDualSenseStillHasEveryButton() {
        val keys = Gamepads.SONY_KEYS.values
        assertEquals("no two buttons share a meaning", keys.size, keys.toSet().size)
        assertEquals(KeyEvent.KEYCODE_BUTTON_A, Gamepads.SONY_KEYS[KeyEvent.KEYCODE_BUTTON_B])
        assertEquals(KeyEvent.KEYCODE_BUTTON_START, Gamepads.SONY_KEYS[KeyEvent.KEYCODE_BUTTON_R2])
    }

    private val frames = mutableListOf<String>()
    private val repairs = mutableListOf<Pair<Int, List<Int>>>()
    private var keyframes = 0
    private val assembler = FrameAssembler(
        { parts, isKey -> frames += (if (isKey) "K" else "") + parts.joinToString("") { String(it.data, it.offset, it.length) } },
        { sequence, missing -> repairs += sequence to missing },
        { keyframes++ },
    ).apply { rttMs = 10.0 }

    private fun video(sequence: Int, text: String, key: Boolean = false, part: Int = 0, parts: Int = 1, now: Long = 0) {
        val flags = (if (key) 1 else 0) or (if (parts > 1) 2 else 0)
        val head = Wire.buffer(if (parts > 1) 9 else 5).putInt(sequence).put(flags.toByte())
        if (parts > 1) head.putShort(part.toShort()).putShort(parts.toShort())
        val data = head.array() + text.toByteArray()
        assembler.receive(data, 0, data.size, now)
    }

    @Test fun reorderedPiecesBecomeFramesInOrder() {
        video(7, "b", key = true, part = 1, parts = 2)
        video(8, "c")
        video(7, "a", key = true, part = 0, parts = 2)
        video(10, "e")
        video(9, "d")
        video(9, "d")
        assertEquals(listOf("Kab", "c", "d", "e"), frames)
        assertEquals(0, keyframes)
    }

    @Test fun missingPiecesAndFramesAreRequested() {
        video(1, "a", key = true)
        video(2, "b", part = 0, parts = 3)
        video(4, "d")
        assembler.maintain(8)
        assertEquals(listOf(2 to listOf(1, 2)), repairs)
        assembler.maintain(9)
        assertEquals("waits for the answer before asking again", 1, repairs.size)
        video(2, "b", part = 1, parts = 3, now = 20)
        video(2, "b", part = 2, parts = 3, now = 20)
        assembler.maintain(29)
        assertEquals(3 to emptyList<Int>(), repairs.last())
        video(3, "c", now = 35)
        assertEquals(listOf("Ka", "bbb", "c", "d"), frames)
        assertEquals(0, keyframes)
    }

    @Test fun anUnrepairedGapWaitsForAKeyframe() {
        video(1, "a", key = true)
        video(3, "c", now = 0)
        assembler.maintain(400)
        assertEquals(1, keyframes)
        assertEquals(1, assembler.lost)
        video(4, "d", now = 410)
        video(5, "e", key = true, now = 420)
        video(6, "f", now = 430)
        assertEquals(listOf("Ka", "Ke", "f"), frames)
    }

    @Test fun sequencesWrapAround() {
        video(-1, "a", key = true)
        video(0, "b")
        video(1, "c")
        assertEquals(listOf("Ka", "b", "c"), frames)
        assertArrayEquals(byteArrayOf(-1, -1, -1, -1, 2, 0), Wire.repair(-1, listOf(2)))
    }
}
