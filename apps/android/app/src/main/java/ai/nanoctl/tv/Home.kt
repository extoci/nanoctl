package ai.nanoctl.tv

import android.animation.ValueAnimator
import android.content.Context
import android.content.SharedPreferences
import android.graphics.Color
import android.graphics.Rect
import android.graphics.drawable.GradientDrawable
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.*
import okhttp3.*
import org.json.JSONObject
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Saved addresses omit the default port. Keep explicit 443, including on a second launch. */
fun endpoint(input: String, previous: String? = null): String? {
    val raw = input.trim().removePrefix("https://").removeSuffix("/")
    val name = raw.substringBefore(':').lowercase()
    if (!Regex("[a-z0-9-]+(\\.[a-z0-9-]+)*").matches(name) || name.all { it.isDigit() || it == '.' }) return null
    val port = if (':' in raw) raw.substringAfter(':').toIntOrNull()?.takeIf { it in 1..65535 } ?: return null else 7337
    val suffix = previous?.substringBefore(':')?.substringAfter('.', "")?.takeIf { it.endsWith(".ts.net") }
    val full = if ('.' !in name && suffix != null) "$name.$suffix" else name
    return if (port == 7337) full else "$full:$port"
}

fun origin(host: String) = "https://" + if (':' in host) host else "$host:7337"

class Home(context: Context, private val prefs: SharedPreferences, val start: (String) -> Unit) : FrameLayout(context) {
    private val ui = TvStyle(context)
    private val tiles = LinearLayout(context).apply { gravity = Gravity.CENTER; clipChildren = false }
    private val content = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER }
    private val devices = ui.text("", 15, true)
    private val note = ui.text("", 16, true)
    private val update = ui.text("", 15)
    private val version = context.packageManager.getPackageInfo(context.packageName, 0).versionName.orEmpty()
    private var checkedAt: Long? = null
    private val heading = ui.text("Your computers", 32)
    private val prompt = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER }
    private val cover = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER }
    private val message = ui.text("", 19)
    private val symbol = ConnectionMark(context)
    private val hint = ui.text("", 15, true)
    private val recent = (listOfNotNull(prefs.getString("host", null)) +
        prefs.getString("recent", "").orEmpty().lines()).mapNotNull { endpoint(it) }.distinct().toMutableList()
    private val cards = linkedMapOf<String, View>()
    private val add = card(null)
    private val searches = mutableListOf<Call>()
    private var transition: ValueAnimator? = null
    private var from = Rect()
    private var amount = 0f
    private var active: String? = null
    private var lastFocus: View = add
    private var editing = false
    val inPrompt get() = editing
    val lastHost get() = recent.firstOrNull()

    init {
        setBackgroundColor(Color.BLACK)
        addView(content, LayoutParams(-1, -1))
        content.addView(ui.text("nanoctl", 18).apply { typeface = ui.mono }, ui.row(44))
        content.addView(heading, ui.row(62))
        content.addView(HorizontalScrollView(context).apply {
            isHorizontalScrollBarEnabled = false
            isFillViewport = true
            isFocusable = false
            addView(tiles, LayoutParams(-2, -1))
        }, LinearLayout.LayoutParams(-1, ui.dp(208)).apply { setMargins(ui.dp(42), 0, ui.dp(42), 0) })
        content.addView(note, ui.row(50))
        content.addView(devices, ui.row(32))
        update.visibility = GONE
        content.addView(update, ui.row(40))
        addView(prompt, LayoutParams(-1, -1))
        addView(cover, LayoutParams(-1, -1))
        cover.addView(symbol, ui.row(94))
        cover.addView(message, ui.row(52))
        cover.addView(hint, ui.row(44))
        prompt.visibility = GONE
        cover.visibility = GONE
        tiles.addView(add)
        recent.forEach { insert(it) }
        lastFocus = cards[lastHost] ?: add
        idle()
        if (recent.isEmpty()) {
            content.alpha = 0f
            content.translationY = ui.dp(14).toFloat()
            content.animate().alpha(1f).translationY(0f).setDuration(600).setInterpolator(ui.ease).start()
        }
        discover()
    }

    private fun card(host: String?): View {
        val view = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            layoutParams = LinearLayout.LayoutParams(ui.dp(256), ui.dp(144)).apply {
                setMargins(ui.dp(12), 0, ui.dp(12), 0)
            }
            if (host == null) addView(ui.text("+", 36), ui.row(60))
            else addView(ImageView(context).apply { setImageResource(R.drawable.icon) }, ui.row(60))
            addView(ui.text(host?.substringBefore('.') ?: "Add a computer", 19), ui.row(35))
            if (host != null) addView(ui.text(host, 14, true), ui.row(24))
        }
        ui.focus(view, host == null)
        view.setOnClickListener {
            lastFocus = view
            if (host == null) edit() else start(host)
        }
        if (host != null) view.setOnLongClickListener { forget(host); true }
        return view
    }

    private fun insert(host: String) {
        if (host in cards) return
        val tile = card(host)
        cards[host] = tile
        tiles.addView(tile, tiles.childCount - 1)
    }

    private fun save() {
        prefs.edit().putString("host", lastHost).putString("recent", recent.joinToString("\n")).apply()
    }

    fun remember(host: String) {
        recent.remove(host)
        recent.add(0, host)
        save()
        insert(host)
        lastFocus = cards.getValue(host)
    }

    private fun discover() {
        for (host in recent.take(3)) {
            val call = client.newCall(Request.Builder().url("${origin(host)}/v1/hosts").build())
            searches.add(call)
            call.enqueue(object : Callback {
                override fun onFailure(call: Call, e: IOException) = Unit
                override fun onResponse(call: Call, response: Response) {
                    val hosts = response.use {
                        if (!it.isSuccessful) return
                        runCatching { JSONObject(it.peekBody(256 * 1024).string()).getJSONArray("hosts") }.getOrNull()
                    } ?: return
                    post {
                        if (call.isCanceled()) return@post
                        for (i in 0 until minOf(hosts.length(), 24)) {
                            val found = endpoint(hosts.optJSONObject(i)?.optString("url") ?: continue) ?: continue
                            if (found !in prefs.getStringSet("hidden", emptySet()).orEmpty()) insert(found)
                        }
                    }
                }
            })
        }
    }

    /** Says when this app is out of date. TVs stay on for days, so look again now and then. */
    private fun checkVersion() {
        val now = SystemClock.elapsedRealtime()
        if (checkedAt?.let { now - it < CHECK_AGAIN_MS } == true) return
        checkedAt = now
        searches.add(Releases.check(version) { newest ->
            post {
                update.visibility = if (newest == null) GONE else VISIBLE
                update.text = "nanoctl $newest is out. This TV has $version. Get it at github.com/extoci/nanoctl/releases"
            }
        })
    }

    private fun showPrompt(title: String) {
        editing = true
        prompt.removeAllViews()
        prompt.setBackgroundColor(Color.BLACK)
        prompt.visibility = VISIBLE
        content.visibility = INVISIBLE
        prompt.addView(ui.text(title, 26), ui.row(70))
    }

    private fun forget(host: String) {
        showPrompt("Remove ${host.substringBefore('.')}?")
        prompt.addView(ui.button("Keep") { idle() }, ui.row(52, 340))
        prompt.addView(ui.button("Remove from this TV") {
            tiles.removeView(cards.remove(host))
            recent.remove(host)
            prefs.edit().putStringSet("hidden", prefs.getStringSet("hidden", emptySet()).orEmpty() + host).apply()
            save()
            lastFocus = cards[lastHost] ?: add
            idle()
        }, ui.row(52, 340, 12))
        prompt.getChildAt(1).requestFocus()
    }

    private fun edit() {
        showPrompt("Add a computer")
        prompt.addView(ui.text("Use the Tailscale name shown on your PC.", 16, true), ui.row(48))
        val field = EditText(context).apply {
            typeface = ui.mono
            textSize = 17f
            hint = "gaming-pc.tailnet.ts.net"
            setTextColor(Color.WHITE)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            setSingleLine()
            imeOptions = EditorInfo.IME_ACTION_GO
            gravity = Gravity.CENTER
        }
        fun submit() {
            val host = endpoint(field.text.toString(), lastHost)
            if (host == null) {
                field.error = "Enter a Tailscale name, optionally with a port."
                field.requestFocus()
                return
            }
            context.getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(field.windowToken, 0)
            editing = false
            start(host)
        }
        field.setOnEditorActionListener { _, id, _ -> (id == EditorInfo.IME_ACTION_GO).also { if (it) submit() } }
        prompt.addView(field, ui.row(60, 480))
        prompt.addView(ui.button("Connect", ::submit), ui.row(52, 340, 16))
        prompt.addView(ui.button("Cancel") { idle() }, ui.row(52, 340, 12))
        field.requestFocus()
    }

    fun controllers(count: Int) {
        devices.text = when (count) {
            0 -> "Pair a controller in Android TV settings to play."
            1 -> "1 controller connected"
            else -> "$count controllers connected"
        }
    }

    fun idle(reason: String = "") {
        editing = false
        active = null
        prompt.visibility = GONE
        content.visibility = VISIBLE
        visibility = VISIBLE
        checkVersion()
        heading.text = if (cards.isEmpty()) "Play on your TV" else "Your computers"
        note.text = reason.ifEmpty {
            if (cards.isEmpty()) "Sign in to Tailscale on your TV and PC." else "OK to connect     ·     Hold OK to remove"
        }
        lastFocus.requestFocus()
        if (cover.visibility == VISIBLE && width > 0) {
            if (lastFocus.width > 0) {
                from = Rect(0, 0, lastFocus.width, lastFocus.height)
                offsetDescendantRectToMyCoords(lastFocus, from)
            }
            move(0f)
        } else {
            cover.visibility = GONE
            content.alpha = 1f
        }
    }

    fun startingVideo(host: String) {
        progress(host, "Starting video…", false)
        symbol.connected()
    }

    fun progress(host: String, text: String, reconnect: Boolean = false) {
        message.text = if (reconnect) "Reconnecting to ${host.substringBefore('.')}…" else text
        hint.text = if (reconnect) "$text    ·    Back to cancel" else "Back to cancel"
        if (host == active && visibility == VISIBLE && cover.alpha == 1f) return
        symbol.reset()
        active = host
        editing = false
        prompt.visibility = GONE
        content.visibility = VISIBLE
        visibility = VISIBLE
        cover.animate().cancel()
        cover.visibility = VISIBLE
        cover.alpha = 1f
        if (reconnect) {
            transition?.end()
            setBackgroundColor(Color.TRANSPARENT)
            content.visibility = INVISIBLE
            cover.setBackgroundColor(0x90000000.toInt())
            cover.clipBounds = null
            return
        }
        val tile = cards[host] ?: lastFocus
        from = Rect(0, 0, tile.width, tile.height)
        offsetDescendantRectToMyCoords(tile, from)
        if (from.isEmpty || !Rect.intersects(from, Rect(0, 0, width, height))) {
            transition?.cancel()
            amount = 1f
            cover.scaleX = 1f
            cover.scaleY = 1f
            cover.translationX = 0f
            cover.translationY = 0f
            cover.setBackgroundColor(Color.BLACK)
            message.alpha = 1f
            hint.alpha = 1f
            content.visibility = INVISIBLE
            return
        }
        move(1f)
    }

    private fun move(target: Float) {
        transition?.cancel()
        cover.animate().cancel()
        setBackgroundColor(Color.BLACK)
        cover.alpha = 1f
        content.animate().cancel()
        content.translationY = 0f
        val bg = GradientDrawable().apply { setColor(0xff0b0b0b.toInt()) }
        cover.background = bg
        transition = ValueAnimator.ofFloat(amount, target).apply {
            duration = if (target == 1f) 750 else 420
            interpolator = ui.ease
            addUpdateListener {
                amount = it.animatedValue as Float
                val rest = 1f - amount
                val w = from.width() * rest + width * amount
                val h = from.height() * rest + height * amount
                cover.scaleX = w / width.coerceAtLeast(1)
                cover.scaleY = h / height.coerceAtLeast(1)
                cover.translationX = (from.exactCenterX() - width / 2f) * rest
                cover.translationY = (from.exactCenterY() - height / 2f) * rest
                bg.cornerRadius = ui.dp(14) * rest / cover.scaleX.coerceAtLeast(0.1f)
                content.alpha = rest
                message.alpha = amount
                hint.alpha = amount
                symbol.scaleX = 1f + rest
                symbol.scaleY = 1f + rest
                if (amount == 0f && target == 0f) {
                    cover.visibility = GONE
                    symbol.reset()
                }
            }
            start()
        }
    }

    fun reveal() {
        active = null
        // Let a fast connection finish the zoom during the fade without delaying input.
        transition?.takeIf { it.isRunning }?.let { it.duration = 300 }
        content.visibility = INVISIBLE
        setBackgroundColor(Color.TRANSPARENT)
        cover.animate().alpha(0f).setDuration(300).withEndAction { visibility = GONE }.start()
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (active == null && !editing) lastFocus.requestFocus()
    }

    override fun onDetachedFromWindow() {
        searches.forEach { it.cancel() }
        transition?.cancel()
        super.onDetachedFromWindow()
    }

    companion object {
        private const val CHECK_AGAIN_MS = 6L * 60 * 60 * 1000
        private val client = OkHttpClient.Builder().callTimeout(5, TimeUnit.SECONDS).followRedirects(false).build()
    }
}
