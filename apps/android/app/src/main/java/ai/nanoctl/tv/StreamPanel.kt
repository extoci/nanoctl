package ai.nanoctl.tv

import android.content.Context
import android.content.SharedPreferences
import android.view.Gravity
import android.view.View
import android.view.animation.PathInterpolator
import android.widget.LinearLayout
import android.widget.ScrollView

data class Picture(val fps: Int, val kbps: Int?, val width: Int, val height: Int)

class StreamPanel(context: Context, private val prefs: SharedPreferences,
                  private val leave: () -> Unit, private val restart: () -> Unit,
                  private val stats: (Boolean) -> Unit, private val silence: () -> Unit) : ScrollView(context) {
    private val ui = TvStyle(context)
    private val list = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        gravity = Gravity.CENTER_HORIZONTAL
        setPadding(ui.dp(24), ui.dp(32), ui.dp(24), ui.dp(32))
        clipChildren = false
    }
    private var host = ""
    private var stream: Session? = null
    private var controllers = emptyMap<Int, Pad>()
    private var page = ""
    private val supported = VideoDecoder.supported()
    private var forcedCodec: String? = null
    private var commandLineCodec = false
    private fun key(name: String) = "$host/$name"
    val sound get() = prefs.getBoolean(key("sound"), true)
    val vibration get() = prefs.getBoolean(key("rumble"), true)
    val showStats get() = prefs.getBoolean("stats", false)
    val codecs: List<String> get() {
        forcedCodec?.let { return supported.filter { codec -> codec == it } }
        val preferred = prefs.getString(key("codec"), null)
        return supported.sortedBy { it != preferred }
    }
    val picture: Picture get() {
        @Suppress("DEPRECATION")
        val mode = context.getSystemService(android.view.WindowManager::class.java).defaultDisplay.mode
        val rate = (mode.refreshRate + 0.5f).toInt()
        val fps = prefs.getInt(key("fps"), 0).takeIf { it > 0 } ?: rate
        val kbps = prefs.getInt(key("kbps"), 0).takeIf { it > 0 }
        val height = prefs.getInt(key("height"), 0)
        return Picture(minOf(fps, rate), kbps,
            if (height == 0) mode.physicalWidth else height * 16 / 9,
            if (height == 0) mode.physicalHeight else height)
    }

    init {
        visibility = GONE
        setBackgroundColor(0xfa101010.toInt())
        isVerticalScrollBarEnabled = false
        addView(list)
    }

    fun configure(address: String, codec: String?) {
        host = address
        forcedCodec = codec
        commandLineCodec = codec != null
    }

    fun retryWithout(codec: String) {
        if (commandLineCodec) return
        forcedCodec = null
        if (prefs.getString(key("codec"), null) == codec) prefs.edit().remove(key("codec")).apply()
    }

    fun open(session: Session, pads: Map<Int, Pad>, focusLeave: Boolean) {
        stream = session
        controllers = pads
        // SurfaceView computes the transparent region at layout time. Keep the
        // panel in its final bounds and animate only the content inside it.
        list.animate().cancel()
        visibility = VISIBLE
        scrollTo(0, 0)
        menu(if (focusLeave) "Disconnect" else "Resume")
        list.translationX = ui.dp(20).toFloat()
        list.alpha = 0.8f
        list.animate().translationX(0f).alpha(1f).setDuration(220)
            .setInterpolator(PathInterpolator(.32f, .72f, 0f, 1f)).start()
    }

    fun refresh(pads: Map<Int, Pad>) {
        controllers = pads
        if (stream != null && page.isEmpty()) menu(findFocus()?.tag as? String ?: "Resume")
    }

    val showing get() = stream != null
    fun close(immediate: Boolean = false) {
        stream = null
        list.animate().cancel()
        if (immediate) visibility = GONE
        else list.animate().translationX(ui.dp(20).toFloat()).alpha(0f).setDuration(120)
            .withEndAction { visibility = GONE }.start()
    }

    fun back() {
        if (page.isEmpty()) close() else menu(page)
    }

    private fun clear(title: String) {
        list.removeAllViews()
        list.addView(ui.text(title, 21), ui.row(48))
    }

    private fun item(title: String, value: String = "", click: () -> Unit): View {
        val button = ui.button(if (value.isEmpty()) title else "$title   ·   $value", click)
        button.tag = title
        list.addView(button, ui.row(46, gap = 9))
        return button
    }

    private fun choices(title: String, items: Map<String, String>, selected: String? = null, pick: (String) -> Unit) {
        page = title
        clear(title)
        var current: View? = null
        items.forEach { (id, name) ->
            val option = item(if (id == selected) "✓  $name" else name) {
                pick(id)
                if (showing) menu(title)
            }
            if (id == selected) current = option
        }
        item("Back") { menu(title) }
        (current ?: list.getChildAt(1)).requestFocus()
    }

    private fun menu(focus: String) {
        val session = stream ?: return
        page = ""
        clear(host.substringBefore('.'))
        fun flag(value: Boolean) = if (value) "On" else "Off"
        controllers.toSortedMap().forEach { (slot, pad) ->
            val model = when (pad.kind) {
                Pad.DUALSHOCK_4 -> "DualShock 4"
                Pad.DUALSENSE -> "DualSense"
                else -> "Controller"
            }
            list.addView(ui.text("P${slot + 1}   ·   $model", 14, muted = true), ui.row(24))
        }
        item("Resume") { close() }
        val selected = when {
            prefs.getInt(key("height"), 0) != 0 -> null
            picture.kbps == 10000 && prefs.getInt(key("fps"), 0) == 60 -> "10000"
            prefs.getInt(key("fps"), 0) != 0 -> null
            picture.kbps == 20000 -> "20000"
            picture.kbps == null -> "0"
            else -> null
        }
        val preset = when (selected) {
            "10000" -> "Balanced"
            "20000" -> "Performance"
            "0" -> "Quality"
            else -> "Custom"
        }
        item("Picture", preset) {
            choices("Picture", mapOf("0" to "Quality", "20000" to "Performance · 20 Mbps",
                "10000" to "Balanced · 60 fps, 10 Mbps"), selected) {
                prefs.edit().putInt(key("kbps"), it.toInt()).putInt(key("fps"), if (it == "10000") 60 else 0)
                    .remove(key("height")).apply()
                session.quality(picture)
            }
        }
        fun limit(title: String, name: String, values: Map<String, String>, current: String) {
            item(title, current) {
                choices(title, values, prefs.getInt(key(name), 0).toString()) {
                    prefs.edit().putInt(key(name), it.toInt()).apply()
                    session.quality(picture)
                }
            }
        }
        limit("Frame limit", "fps", mapOf("0" to "Match TV") +
            listOf(30, 60, 90, 120).associate { "$it" to "$it fps" }, "${picture.fps} fps")
        limit("Bitrate", "kbps", mapOf("0" to "No viewer limit") +
            listOf(10, 20, 30, 50, 75, 100).associate { "${it*1000}" to "$it Mbps" },
            picture.kbps?.let { "${it/1000} Mbps" } ?: "Uncapped")
        limit("Resolution", "height", mapOf("0" to "Match TV", "720" to "720p", "1080" to "1080p",
            "1440" to "1440p", "2160" to "4K"), "${picture.height}p")
        if (session.availableCodecs.size > 1) item("Codec", session.currentCodec.uppercase()) {
            choices("Codec", session.availableCodecs.associateWith { it.uppercase() }, session.currentCodec) {
                commandLineCodec = false
                forcedCodec = it
                prefs.edit().putString(key("codec"), it).apply()
                if (it != session.currentCodec) restart()
            }
        }
        if (session.displays.size > 1) item("Display") { choices("Display", session.displays, pick = session::display) }
        item("Game audio", flag(sound)) {
            prefs.edit().putBoolean(key("sound"), !sound).apply()
            session.audio(sound)
            menu("Game audio")
        }
        if (session.outputs.isNotEmpty()) item("Audio output") {
            choices("Audio output", mapOf("" to "System default") + session.outputs) { session.output(it.ifEmpty { null }) }
        }
        if (controllers.values.any { it.rumble }) item("Rumble", flag(vibration)) {
            prefs.edit().putBoolean(key("rumble"), !vibration).apply()
            silence()
            menu("Rumble")
        }
        item("Stats", flag(showStats)) {
            prefs.edit().putBoolean("stats", !showStats).apply()
            stats(showStats)
            menu("Stats")
        }
        session.recording?.let { enabled ->
            item("Log everything", flag(enabled)) { session.record(!enabled) }
        }
        item("Disconnect", click = leave)
        (list.findViewWithTag<View>(focus) ?: list.getChildAt(1)).requestFocus()
    }
}
