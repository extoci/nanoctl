package ai.nanoctl.tv

import android.animation.ValueAnimator
import android.content.Context
import android.graphics.*
import android.view.View

/** The same lock and controller contours as desktop art.rs, sampled from bottom centre. */
class ConnectionMark(context: Context) : View(context) {
    private val lock = sample(Path().apply {
        moveTo(0f, 45.5f)
        lineTo(-28f, 45.5f)
        arcTo(-39f, 23.5f, -17f, 45.5f, 90f, 90f, false)
        arcTo(-39f, -.5f, -17f, 21.5f, 180f, 90f, false)
        lineTo(-26.5f, -.5f)
        arcTo(-26.5f, -38.5f, 26.5f, 14.5f, 180f, 180f, false)
        lineTo(26.5f, -.5f)
        arcTo(17f, -.5f, 39f, 21.5f, 270f, 90f, false)
        arcTo(17f, 23.5f, 39f, 45.5f, 0f, 90f, false)
        close()
    })
    private val pad = sample(Path().apply {
        moveTo(0f, 19f)
        lineTo(-12f, 19f)
        cubicTo(-21f,19f,-25f,25f,-31f,34f)
        cubicTo(-41f,47f,-57f,43f,-57f,27f)
        cubicTo(-57f,8f,-46f,-26f,-30f,-31f)
        cubicTo(-20f,-35f,-15f,-28f,-8f,-28f)
        lineTo(8f,-28f)
        cubicTo(15f,-28f,20f,-35f,30f,-31f)
        cubicTo(46f,-26f,57f,8f,57f,27f)
        cubicTo(57f,43f,41f,47f,31f,34f)
        cubicTo(25f,25f,21f,19f,12f,19f)
        close()
    })
    private val outline = Path()
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private var t = 0f
    private var motion: ValueAnimator? = null

    private fun sample(path: Path): Array<FloatArray> {
        val measure = PathMeasure(path, true)
        return Array(240) { i -> FloatArray(2).also { measure.getPosTan(i * measure.length / 240f, it, null) } }
    }

    fun reset() {
        motion?.cancel()
        t = 0f
        invalidate()
    }

    fun connected() {
        motion?.cancel()
        motion = ValueAnimator.ofFloat(t, 1f).apply {
            duration = 500
            interpolator = android.animation.TimeInterpolator { x ->
                val u = minOf(x, 1f - x)
                val v = 8f * u * u * u * u
                if (x < .5f) v else 1f - v
            }
            addUpdateListener { t = it.animatedValue as Float; invalidate() }
            start()
        }
    }

    override fun onDraw(canvas: Canvas) {
        canvas.translate(width / 2f, height / 2f)
        canvas.scale(height / 128f, height / 128f)
        outline.rewind()
        for (i in lock.indices) {
            val x = lock[i][0] * (1 - t) + pad[i][0] * t
            val y = lock[i][1] * (1 - t) + pad[i][1] * t
            if (i == 0) outline.moveTo(x, y) else outline.lineTo(x, y)
        }
        outline.close()
        val h = (1 - t / .45f).coerceAtLeast(0f)
        if (h > 0) {
            outline.moveTo(-15.5f * h, -6f + 5.5f * h)
            outline.arcTo(-15.5f * h, -6f - 21.5f * h, 15.5f * h, -6f + 9.5f * h, 180f, 180f, false)
            outline.lineTo(15.5f * h, -6f + 5.5f * h)
            outline.close()
        }
        outline.fillType = Path.FillType.EVEN_ODD
        paint.color = Color.WHITE
        canvas.drawPath(outline, paint)
        paint.color = Color.BLACK
        paint.alpha = (255 * (1 - t / .3f)).toInt().coerceIn(0, 255)
        canvas.drawCircle(0f, 18f, 5.6f, paint)
        canvas.drawRoundRect(-2.4f, 19f, 2.4f, 32f, 2.4f, 2.4f, paint)
        paint.alpha = (255 * (t - .6f) / .4f).toInt().coerceIn(0, 255)
        canvas.drawRoundRect(-36.5f, -10.5f, -19.5f, -4.9f, 1.8f, 1.8f, paint)
        canvas.drawRoundRect(-30.8f, -16.2f, -25.2f, .8f, 1.8f, 1.8f, paint)
        canvas.drawCircle(-13f, 6f, 6f, paint)
        canvas.drawCircle(13f, 6f, 6f, paint)
        canvas.drawCircle(28f, -16f, 3.3f, paint)
        canvas.drawCircle(36f, -8f, 3.3f, paint)
        canvas.drawCircle(28f, 0f, 3.3f, paint)
        canvas.drawCircle(20f, -8f, 3.3f, paint)
    }
}
