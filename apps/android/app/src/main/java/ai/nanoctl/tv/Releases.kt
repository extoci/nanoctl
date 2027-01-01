package ai.nanoctl.tv

import okhttp3.*
import org.json.JSONArray
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Looks for a newer TV app on GitHub. Android has no way to replace a sideloaded app quietly. */
object Releases {
    private const val LIST = "https://api.github.com/repos/extoci/nanoctl/releases?per_page=30"
    private val version = Regex("v?(\\d+)\\.(\\d+)\\.(\\d+)(?:-[a-z]+\\.(\\d+))?")
    private val client = OkHttpClient.Builder().callTimeout(15, TimeUnit.SECONDS).build()

    private fun parts(name: String) = version.matchEntire(name)?.groupValues?.drop(1)
        // A finished version comes after its previews.
        ?.map { it.toIntOrNull() ?: Int.MAX_VALUE }

    private fun isNewer(a: String, b: String): Boolean {
        val (left, right) = (parts(a) ?: return false) to (parts(b) ?: return false)
        return left.zip(right).firstOrNull { it.first != it.second }?.let { it.first > it.second } ?: false
    }

    /** The newest version above [current] that has a TV app. Finished versions ignore previews. */
    fun newest(list: String, current: String): String? {
        val releases = JSONArray(list)
        var best = current
        for (i in 0 until releases.length()) {
            val release = releases.getJSONObject(i)
            if (release.getBoolean("draft") || release.getBoolean("prerelease") && '-' !in current) continue
            val files = release.getJSONArray("assets")
            if ((0 until files.length()).none { files.getJSONObject(it).getString("name").endsWith(".apk") }) continue
            val name = release.getString("tag_name").removePrefix("v")
            if (isNewer(name, best)) best = name
        }
        return best.takeIf { it != current }
    }

    /** Calls back on another thread, and only when GitHub answered. */
    fun check(current: String, done: (String?) -> Unit): Call {
        val call = client.newCall(Request.Builder().url(LIST).build())
        call.enqueue(object : Callback {
            override fun onFailure(call: Call, e: IOException) = Unit
            override fun onResponse(call: Call, response: Response) {
                val found = response.use {
                    if (!it.isSuccessful) return
                    runCatching { newest(it.peekBody(4L * 1024 * 1024).string(), current) }.getOrElse { return }
                }
                done(found)
            }
        })
        return call
    }
}
