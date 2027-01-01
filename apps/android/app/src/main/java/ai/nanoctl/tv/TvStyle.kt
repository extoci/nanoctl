package ai.nanoctl.tv

import android.content.Context
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.view.animation.PathInterpolator
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.roundToInt

class TvStyle(private val context: Context) {
    val mono = Typeface.createFromAsset(context.assets, "GeistMono-Regular.ttf")
    private val regular = Typeface.createFromAsset(context.assets, "Geist-Regular.ttf")
    private val medium = Typeface.createFromAsset(context.assets, "Geist-Medium.ttf")
    val ease = PathInterpolator(0.2f, 0.7f, 0.2f, 1f)
    fun dp(n: Int) = (n * context.resources.displayMetrics.density).roundToInt()
    fun row(height: Int, width: Int = -1, gap: Int = 0) =
        LinearLayout.LayoutParams(if (width == -1) -1 else dp(width), dp(height)).apply { topMargin = dp(gap) }

    fun text(value: String, size: Int, muted: Boolean = false) = TextView(context).apply {
        text = value
        typeface = if (muted) regular else medium
        textSize = size.toFloat()
        gravity = Gravity.CENTER
        setTextColor(if (muted) 0xffa9a8a5.toInt() else 0xfff5f5f4.toInt())
        maxLines = 1
        ellipsize = TextUtils.TruncateAt.END
        setPadding(dp(12), 0, dp(12), 0)
    }

    fun button(value: String, action: () -> Unit) = text(value, 16).apply {
        focus(this)
        setOnClickListener { action() }
    }

    fun focus(view: View, dashed: Boolean = false) {
        fun shape(active: Boolean) = GradientDrawable().apply {
            cornerRadius = dp(14).toFloat()
            setColor(if (active) 0xff222221.toInt() else 0xff0b0b0b.toInt())
            if (active) setStroke(dp(2), 0xfff5f5f4.toInt())
            else if (dashed) setStroke(dp(1), 0xff636361.toInt(), dp(5).toFloat(), dp(5).toFloat())
            else setStroke(dp(1), 0xff2c2c2b.toInt())
        }
        view.background = StateListDrawable().apply {
            addState(intArrayOf(android.R.attr.state_focused), shape(true))
            addState(intArrayOf(), shape(false))
        }
        view.isFocusable = true
        view.isFocusableInTouchMode = true
        view.setOnFocusChangeListener { v, focused ->
            val scale = if (focused) 1.05f else 1f
            v.animate().scaleX(scale).scaleY(scale).setDuration(160).setInterpolator(ease).start()
        }
        view.setOnKeyListener { v, _, event ->
            if (event.keyCode == android.view.KeyEvent.KEYCODE_DPAD_CENTER ||
                event.keyCode == android.view.KeyEvent.KEYCODE_ENTER ||
                event.keyCode == android.view.KeyEvent.KEYCODE_BUTTON_A) {
                val scale = if (event.action == android.view.KeyEvent.ACTION_DOWN) 0.975f else 1.05f
                v.animate().scaleX(scale).scaleY(scale).setDuration(90).start()
            }
            false
        }
    }
}
