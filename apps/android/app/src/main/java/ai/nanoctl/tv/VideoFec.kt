package ai.nanoctl.tv

import kotlin.experimental.xor

/** Cauchy Reed-Solomon rows from udp_transport.rs. Each row includes the two length bytes. */
class VideoFec(private val count: Int, private val size: Int) {
    private val rows = linkedMapOf<Int, ByteArray>()

    fun add(index: Int, total: Int, data: ByteArray, offset: Int, length: Int) {
        if (total == count && length == size && index !in rows) {
            rows[index] = data.copyOfRange(offset, offset + length)
        }
    }

    /** Solve only for packets still missing. Never commit a partial or malformed solution. */
    fun recover(parts: Array<Slice?>, missing: Int): Boolean {
        if (missing !in 1..rows.size) return false
        val gaps = parts.indices.filter { parts[it] == null }
        val indices = rows.keys.take(missing)
        val matrix = Array(missing) { i -> ByteArray(missing + size).also { row ->
            fun coefficient(part: Int) = inverse[indices[i] xor (count + part)]
            gaps.forEachIndexed { column, part -> row[column] = coefficient(part).toByte() }
            rows.getValue(indices[i]).copyInto(row, missing)
            for ((part, slice) in parts.withIndex()) {
                if (slice == null) continue
                if (slice.length > size - 2) return false
                val table = product[coefficient(part)]
                row[missing] = row[missing] xor table[slice.length and 255]
                row[missing + 1] = row[missing + 1] xor table[slice.length shr 8]
                for (j in 0 until slice.length) {
                    val at = missing + 2 + j
                    row[at] = row[at] xor table[slice.data[slice.offset + j].toInt() and 255]
                }
            }
        } }
        // Every square submatrix of the Cauchy matrix is invertible.
        for ((column, pivot) in matrix.withIndex()) {
            val scale = product[inverse[pivot[column].toInt() and 255]]
            for (j in column until pivot.size) pivot[j] = scale[pivot[j].toInt() and 255]
            for (other in matrix) {
                if (other === pivot) continue
                val table = product[other[column].toInt() and 255]
                for (j in column until pivot.size) other[j] = other[j] xor table[pivot[j].toInt() and 255]
            }
        }
        val recovered = matrix.map { row ->
            val length = (row[missing].toInt() and 255) or ((row[missing + 1].toInt() and 255) shl 8)
            if (length !in 1..size - 2) return false
            Slice(row, missing + 2, length)
        }
        gaps.forEachIndexed { i, part -> parts[part] = recovered[i] }
        return true
    }

    private companion object {
        val inverse = IntArray(256)
        val product = Array(256) { ByteArray(256) }
        init {
            val log = IntArray(256)
            var x = 1
            val exp = IntArray(255) { i ->
                log[x] = i
                val value = x
                x = x shl 1
                if (x >= 256) x = x xor 0x11d
                value
            }
            for (a in 1..255) {
                inverse[a] = exp[(255 - log[a]) % 255]
                for (b in 1..255) product[a][b] = exp[(log[a] + log[b]) % 255].toByte()
            }
        }
    }
}
