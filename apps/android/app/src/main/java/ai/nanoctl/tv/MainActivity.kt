package ai.nanoctl.tv

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.hardware.input.InputManager
import android.net.wifi.WifiManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.roundToInt

class MainActivity : Activity(), SurfaceHolder.Callback, Session.Listener, InputManager.InputDeviceListener {
    private val main = Handler(Looper.getMainLooper())
    private val preferences by lazy { getSharedPreferences("nanoctl", Context.MODE_PRIVATE) }
    private lateinit var video: SurfaceView
    private lateinit var form: LinearLayout
    private lateinit var address: EditText
    private lateinit var connect: Button
    private lateinit var status: TextView
    private lateinit var stats: TextView
    private lateinit var wifi: WifiManager.WifiLock
    private val gamepads = Gamepads { session?.setPads(it) }
    private var session: Session? = null
    private var host: String? = null
    private var hasSurface = false
    private var attempts = 0
    private val reconnect = Runnable { open() }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        useFastestDisplayMode()
        buildViews()
        wifi = applicationContext.getSystemService(WifiManager::class.java)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "nanoctl")
        getSystemService(InputManager::class.java).registerInputDeviceListener(this, main)
        gamepads.refresh()
        address.setText(preferences.getString(HOST, ""))
        onNewIntent(intent)
    }

    /** `am start … --es host <name>` connects without typing on a remote. */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val wanted = intent.getStringExtra(HOST) ?: return
        disconnect()
        address.setText(wanted)
        begin()
    }

    /** A TV can offer several rates. Keep its resolution and take the smoothest. */
    private fun useFastestDisplayMode() {
        @Suppress("DEPRECATION") val display = windowManager.defaultDisplay
        val best = display.supportedModes
            .filter { it.physicalWidth == display.mode.physicalWidth && it.physicalHeight == display.mode.physicalHeight }
            .maxByOrNull { it.refreshRate } ?: return
        if (best.modeId != display.mode.modeId) {
            window.attributes = window.attributes.apply { preferredDisplayModeId = best.modeId }
        }
    }

    private fun buildViews() {
        val density = resources.displayMetrics.density
        fun dp(value: Int) = (value * density).toInt()
        video = SurfaceView(this).apply { holder.addCallback(this@MainActivity) }
        status = TextView(this).apply {
            textSize = 18f
            setTextColor(Color.LTGRAY)
            gravity = Gravity.CENTER
        }
        stats = TextView(this).apply {
            textSize = 12f
            setTextColor(Color.WHITE)
            setBackgroundColor(0x99000000.toInt())
            setPadding(dp(10), dp(6), dp(10), dp(6))
            visibility = View.GONE
        }
        address = EditText(this).apply {
            hint = "PC name, for example gaming-pc.tailnet.ts.net"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            imeOptions = EditorInfo.IME_ACTION_GO
            setSingleLine()
            setOnEditorActionListener { _, _, _ -> begin(); true }
        }
        connect = Button(this).apply {
            text = "Connect"
            setOnClickListener { begin() }
        }
        val title = TextView(this).apply {
            text = "nanoctl"
            textSize = 40f
            setTextColor(Color.WHITE)
            gravity = Gravity.CENTER
        }
        form = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.BLACK)
            gravity = Gravity.CENTER
            val row = LinearLayout.LayoutParams(dp(440), WRAP_CONTENT).apply { bottomMargin = dp(16) }
            listOf(title, address, connect, status).forEach { addView(it, row) }
        }
        setContentView(FrameLayout(this).apply {
            addView(video, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(form, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(stats, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.TOP or Gravity.START)
                .apply { setMargins(dp(24), dp(16), 0, 0) })
        })
    }

    private fun begin() {
        val name = address.text.toString().trim().removePrefix("https://").substringBefore('/').substringBefore(':')
        if (name.isEmpty()) return
        host = name
        attempts = 0
        preferences.edit().putString(HOST, name).apply()
        open()
    }

    private fun open() {
        val name = host ?: return
        if (!hasSurface || session != null) return
        status.text = "Connecting to $name"
        wifi.acquire()
        @Suppress("DEPRECATION") val rate = windowManager.defaultDisplay.refreshRate.roundToInt()
        val only = intent.getStringExtra("codec")
        session = Session(name, video.holder.surface, only?.let(::listOf) ?: VideoDecoder.supported(), rate, this).apply {
            setPads(gamepads.snapshot())
            start()
        }
    }

    private fun disconnect() {
        main.removeCallbacks(reconnect)
        host = null
        close()
        status.text = ""
        connect.requestFocus()
    }

    private fun close() {
        session?.stop()
        session = null
        if (wifi.isHeld) wifi.release()
        form.visibility = View.VISIBLE
        stats.visibility = View.GONE
    }

    override fun onStatus(text: String) { status.text = text }

    override fun onStreaming() {
        attempts = 0
        form.visibility = View.GONE
        if (preferences.getBoolean(STATS, true)) stats.visibility = View.VISIBLE
    }

    override fun onStats(text: String) { stats.text = text }

    override fun onEnded(reason: String, retry: Boolean) {
        close()
        status.text = reason
        if (!retry || attempts >= 5) {
            host = null
            return
        }
        attempts++
        main.postDelayed(reconnect, 1_000L * attempts)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val streaming = session != null && form.visibility == View.GONE
        if (!streaming) return super.dispatchKeyEvent(event)
        if (gamepads.onKey(event)) return true
        val pressed = event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0
        when (event.keyCode) {
            KeyEvent.KEYCODE_BACK -> if (pressed) disconnect()
            KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER -> if (pressed) {
                val show = stats.visibility != View.VISIBLE
                stats.visibility = if (show) View.VISIBLE else View.GONE
                preferences.edit().putBoolean(STATS, show).apply()
            }
            else -> return super.dispatchKeyEvent(event)
        }
        return true
    }

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean =
        (session != null && form.visibility == View.GONE && gamepads.onMotion(event)) ||
            super.dispatchGenericMotionEvent(event)

    override fun onInputDeviceAdded(id: Int) = gamepads.refresh()
    override fun onInputDeviceRemoved(id: Int) = gamepads.refresh()
    override fun onInputDeviceChanged(id: Int) = gamepads.refresh()

    override fun surfaceCreated(holder: SurfaceHolder) {
        hasSurface = true
        open()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        hasSurface = false
        main.removeCallbacks(reconnect)
        close()
    }

    override fun onDestroy() {
        getSystemService(InputManager::class.java).unregisterInputDeviceListener(this)
        disconnect()
        super.onDestroy()
    }

    private companion object {
        const val HOST = "host"
        const val STATS = "stats"
    }
}
