package ai.nanoctl.tv

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.hardware.input.InputManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView


class MainActivity : Activity(), SurfaceHolder.Callback, Session.Listener, InputManager.InputDeviceListener {
    private val main = Handler(Looper.getMainLooper())
    private val preferences by lazy { getSharedPreferences("nanoctl", Context.MODE_PRIVATE) }
    private lateinit var video: SurfaceView
    private lateinit var home: Home
    private lateinit var panel: StreamPanel
    private var closing: Thread? = null
    private var streaming = false
    private var resuming = false
    private var foreground = false
    private var waitingToOpen = false
    private lateinit var stats: TextView
    private lateinit var wifi: WifiManager.WifiLock
    private val gamepads: Gamepads = Gamepads {
        if (!streaming) home.controllers(it.size)
        if (panel.showing) panel.refresh(it)
        session?.setPads(it)
    }
    private var session: Session? = null
    private var host: String? = null
    private var hasSurface = false
    private var attempts = 0
    private val failedCodecs = mutableSetOf<String>()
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
        home.controllers(gamepads.snapshot().size)
        onNewIntent(intent)
    }

    /** Android otherwise saves up stick movement and delivers it once per screen refresh. */
    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (Build.VERSION.SDK_INT >= 30) video.requestUnbufferedDispatch(InputDevice.SOURCE_CLASS_JOYSTICK)
    }

    /** `am start … --es host <name>` connects without typing on a remote. */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val wanted = intent.getStringExtra(HOST) ?: return
        disconnect()
        begin(wanted, intent.getStringExtra("codec"))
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
        home = Home(this, preferences) { begin(it) }
        panel = StreamPanel(this, preferences, ::disconnect, ::restart, ::showStats, gamepads::reset)
        stats = TextView(this).apply {
            textSize = 14f
            typeface = TvStyle(context).mono
            setTextColor(Color.WHITE)
            setBackgroundColor(0x99000000.toInt())
            setPadding(dp(10), dp(6), dp(10), dp(6))
            visibility = View.GONE
        }
        setContentView(FrameLayout(this).apply {
            addView(video, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(home, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
            addView(stats, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.TOP or Gravity.START)
                .apply { setMargins(dp(48), dp(28), 0, 0) })
            addView(panel, FrameLayout.LayoutParams(dp(344), MATCH_PARENT, Gravity.END))
        })
    }

    private fun begin(value: String, codec: String? = null) {
        val name = endpoint(value, home.lastHost) ?: return home.idle("Enter the PC’s Tailscale name.")
        failedCodecs.clear()
        panel.configure(name, codec)
        if (panel.codecs.isEmpty()) return home.idle("This TV has no compatible hardware decoder.")
        host = name
        attempts = 0
        resuming = false
        home.progress(name, "Connecting to ${name.substringBefore('.')}…")
        open()
    }

    private fun open() {
        val name = host ?: return
        if (!hasSurface || session != null) return
        if (closing != null) {
            waitingToOpen = true
            return
        }
        val candidates = panel.codecs.filterNot { it in failedCodecs }
        if (candidates.isEmpty()) {
            host = null
            return home.idle("The TV could not start the video decoder. Try another codec.")
        }
        wifi.acquire()
        session = Session(name, video.holder.surface, candidates, panel.picture, panel.sound, this).apply {
            setPads(gamepads.snapshot())
            start()
        }
    }

    private fun restart() {
        failedCodecs.clear()
        close()
        host?.let { home.progress(it, "Changing codec…", true) }
        open()
    }

    private fun disconnect() {
        host = null
        close()
        home.controllers(gamepads.snapshot().size)
        home.idle()
    }

    private fun close() {
        main.removeCallbacks(reconnect)
        waitingToOpen = false
        streaming = false
        panel.close(true)
        val receiver = session?.stop()
        session = null
        if (receiver != null) {
            closing = receiver
            Thread({
                receiver.join()
                main.post {
                    if (closing === receiver) {
                        closing = null
                        if (waitingToOpen) {
                            waitingToOpen = false
                            open()
                        }
                    }
                }
            }, "nanoctl-close").start()
        }
        if (wifi.isHeld) wifi.release()
        gamepads.reset()
        stats.visibility = View.GONE
    }

    private fun showStats(visible: Boolean) {
        stats.visibility = if (visible) View.VISIBLE else View.GONE
    }

    private fun showPanel(focusLeave: Boolean) {
        val current = session ?: return
        gamepads.reset()
        current.setPads(gamepads.snapshot())
        panel.open(current, gamepads.snapshot(), focusLeave)
    }

    override fun onStartingVideo() { host?.let(home::startingVideo) }

    override fun onOptions() = panel.refresh(gamepads.snapshot())

    override fun onRumble(effect: Rumble) {
        if (foreground && streaming && !panel.showing && panel.vibration) gamepads.rumble(effect)
    }

    override fun onStreaming() {
        attempts = 0
        streaming = true
        resuming = true
        host?.let(home::remember)
        home.reveal()
        stats.text = ""
        showStats(panel.showStats)
        if (!preferences.getBoolean("shareHint", false) && gamepads.snapshot().isNotEmpty()) {
            android.widget.Toast.makeText(this, "Press Share, Create or View for stream controls",
                android.widget.Toast.LENGTH_LONG).show()
            preferences.edit().putBoolean("shareHint", true).apply()
        }
    }

    override fun onStats(text: String) { stats.text = text }

    override fun onEnded(reason: String, retry: Boolean) {
        val failed = session?.failedDecoder
        close()
        if (retry && failed != null && failedCodecs.add(failed)) {
            panel.retryWithout(failed)
            open()
            return
        }
        if (!retry || attempts >= 5) {
            host = null
            home.idle(reason)
            return
        }
        attempts++
        host?.let { home.progress(it, "$reason  Retrying in ${attempts}s…", resuming) }
        main.postDelayed(reconnect, 1_000L * attempts)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val controller = event.device?.takeIf(Gamepads::isGamepad)
        val unmapped = controller?.let(Gamepads::isUnmapped) == true
        val key = Gamepads.mappedKey(event.keyCode, unmapped)
        if (streaming && (key == KeyEvent.KEYCODE_BUTTON_SELECT ||
                controller != null && (key == KeyEvent.KEYCODE_MEDIA_RECORD || key == KeyEvent.KEYCODE_BACK))) {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) {
                if (panel.showing) panel.close() else showPanel(false)
            }
            return true
        }
        if (streaming && !panel.showing && controller != null && gamepads.onKey(event, key, unmapped)) return true
        val navigation = Gamepads.navigationKey(key)
        val back = navigation == KeyEvent.KEYCODE_BACK
        val released = event.action == KeyEvent.ACTION_UP
        if (panel.showing) {
            if (back) {
                if (released) panel.back()
                return true
            }
            return dispatchNavigation(event, navigation)
        }
        if (!streaming) {
            if (host != null) {
                if (back && released) disconnect()
                return true
            }
            if (home.inPrompt && back) {
                if (released) home.idle()
                return true
            }
            return dispatchNavigation(event, navigation)
        }
        when (navigation) {
            KeyEvent.KEYCODE_DPAD_UP, KeyEvent.KEYCODE_DPAD_DOWN, KeyEvent.KEYCODE_DPAD_LEFT,
            KeyEvent.KEYCODE_DPAD_RIGHT, KeyEvent.KEYCODE_NUMPAD_ENTER,
            KeyEvent.KEYCODE_BACK, KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_MENU ->
                if (released) showPanel(back)
            else -> return super.dispatchKeyEvent(event)
        }
        return true
    }

    private fun dispatchNavigation(event: KeyEvent, code: Int): Boolean {
        if (code == event.keyCode) return super.dispatchKeyEvent(event)
        return super.dispatchKeyEvent(KeyEvent(event.downTime, event.eventTime, event.action, code,
            event.repeatCount, event.metaState, event.deviceId, event.scanCode, event.flags, event.source))
    }

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean =
        (streaming && !panel.showing && gamepads.onMotion(event)) || super.dispatchGenericMotionEvent(event)

    override fun onResume() {
        super.onResume()
        foreground = true
    }

    override fun onPause() {
        foreground = false
        gamepads.reset()
        session?.setPads(gamepads.snapshot())
        super.onPause()
    }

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
        close()
        // Android requires that no decoder still writes to a destroyed Surface.
        closing?.join()
        host?.let { home.progress(it, "Waiting for video…", resuming) }
    }

    override fun onDestroy() {
        getSystemService(InputManager::class.java).unregisterInputDeviceListener(this)
        disconnect()
        super.onDestroy()
    }

    private companion object {
        const val HOST = "host"
    }
}
