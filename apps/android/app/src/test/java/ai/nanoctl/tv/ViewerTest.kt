package ai.nanoctl.tv

import org.junit.Assert.*
import org.junit.Test

class ViewerTest {
    @Test fun recoverTwoMissingFragmentsIncludingAShortTailFromHostGoldenPackets() {
        var picture: List<Slice>? = null
        val frames = FrameAssembler({ parts, _ -> picture = parts }, { _, _ -> }, {})
        val first = Wire.buffer(25).putInt(0x12345678).put(3).putShort(0).putShort(3)
            .put(ByteArray(16) { it.toByte() }).array()
        val pool = VideoPackets()
        val buffer = pool.acquire()
        first.copyInto(buffer)
        frames.receive(buffer, 0, first.size, 1)
        for (hex in listOf("78563412110100030002f200d39a054ce57ef08a067cf288f389077d",
            "78563412110000030002b500f17da12d3eda542ea2d8562c572da3d9")) {
            val packet = hex.chunked(2).map { it.toInt(16).toByte() }.toByteArray()
            frames.parity(packet, 0, packet.size, 2)
        }
        val result = picture!!.map { it.data.copyOfRange(it.offset, it.offset + it.length) }
        assertArrayEquals(ByteArray(16) { (255 - it).toByte() }, result[1])
        assertArrayEquals(byteArrayOf(-86, 85, 0, -1, 66), result[2])
        pool.recycle(picture!!)
        assertSame(buffer, pool.acquire())
        assertEquals(buffer.size, pool.acquire().size)
    }

    @Test fun customPortsSurviveDiscoveryAndReconnect() {
        assertEquals("https://pc.example.ts.net:7337", origin(endpoint("pc", "studio.example.ts.net:443")!!))
        assertEquals("https://pc.example.ts.net:443", origin(endpoint("https://pc.example.ts.net:443/")!!))
        assertEquals("pc.example.ts.net:17337", endpoint("PC.example.ts.net:17337"))
        for (invalid in listOf("pc@other", "pc:0", "pc:65536", "http://pc", "pc/path", "pc?x", "pc#id")) {
            assertNull(endpoint(invalid))
        }
    }

    @Test fun aNewerReleaseIsOnlyOfferedWhenThisTvCanUseIt() {
        fun release(tag: String, preview: Boolean, file: String = "nanoctl-android-tv-early-prealpha.apk") =
            """{"tag_name":"$tag","draft":false,"prerelease":$preview,"assets":[{"name":"$file"}]}"""
        val list = listOf(release("v3.1.0-alpha.9", true), release("v3.1.0-alpha.12", true),
            release("v3.0.1", false), release("v3.2.0", false, "nanoctl-ios.ipa")).joinToString(",", "[", "]")
        assertEquals("3.1.0-alpha.12", Releases.newest(list, "3.1.0-alpha.11"))
        assertEquals("3.0.1", Releases.newest(list, "3.0.0"))
        assertNull(Releases.newest(list, "3.1.0-alpha.12"))
        assertNull(Releases.newest(list, "3.1.0"))
    }

    @Test fun lateRumbleCannotRestartAStoppedPad() {
        val feedback = ControllerFeedback()
        fun receive(seq: Int, strength: Int): Rumble? {
            val payload = Wire.buffer(14).putInt(seq).put(19).put(1).put(2).put(6)
                .putShort(strength.toShort()).putShort(0).putShort(0).array()
            val packet = Wire.packet(Wire.FEEDBACK, 42, payload)
            return feedback.receive(packet, packet.size)
        }
        assertEquals(Rumble(2, 255, 750), receive(-1, 65535))
        assertEquals(Rumble(2, 0, 750), receive(0, 0))
        assertNull(receive(-1, 65535))
        assertNull(receive(0, 65535))
    }

    @Test fun hapticsIgnoreSpeakerDataAndRejectIncompleteStereo() {
        val feedback = ControllerFeedback()
        fun receive(flags: Int, size: Int): Rumble? {
            val header = Wire.buffer(8).put(1).putInt(5).putShort(3000).put(flags.toByte())
            val packet = Wire.packet(Wire.HAPTICS, 42, header.array() + ByteArray(size) { 64 })
            return feedback.receive(packet, packet.size)
        }
        assertNull(receive(3, 120))
        assertNull(receive(1, 119))
        assertEquals(Rumble(1, 180, 60), receive(0, 120))
    }

    @Test fun openingFrameReceiptsNeverSkipAGapOrCountDuplicates() {
        val progress = VideoProgress()
        fun receive(part: Int): ByteArray? {
            val packet = Wire.packet(Wire.VIDEO, 0,
                Wire.buffer(1169).putInt(25).put(3).putShort(part.toShort()).putShort(11).array())
            packet[1] = 2
            return progress.receipt(packet, packet.size)
        }
        for (part in listOf(0, 1, 3, 4, 4, 5, 6, 7, 8, 9)) assertNull(receive(part))
        assertArrayEquals(byteArrayOf(25, 0, 0, 0, 10, 0), receive(2))
        assertNull(receive(10))
    }
}
