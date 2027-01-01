package ai.nanoctl.tv

import android.os.VibrationEffect
import android.os.Vibrator
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import kotlin.math.abs
import kotlin.math.roundToInt

/** Turns Android controller events into XInput state. Runs on the main thread. */
class Gamepads(private val onChange: (Map<Int, Pad>) -> Unit) {
    private val slots = HashMap<Int, Int>()
    private val pads = HashMap<Int, Pad>()

    private val motors = HashMap<Int, Vibrator>()

    fun rumble(effect: Rumble) {
        val motor = motors[effect.slot] ?: return
        runCatching {
            if (effect.amplitude == 0) motor.cancel()
            else motor.vibrate(VibrationEffect.createOneShot(effect.durationMs, effect.amplitude))
        }
    }


    fun reset() {
        motors.values.forEach { runCatching { it.cancel() } }
        pads.replaceAll { _, pad -> Pad(kind = pad.kind, rumble = pad.rumble) }
    }

    fun snapshot(): Map<Int, Pad> = HashMap(pads)

    /** Shows connected controllers to the PC before their first button press. */
    fun refresh() {
        val present = InputDevice.getDeviceIds().filter { InputDevice.getDevice(it)?.let(::isGamepad) == true }
        val before = slots.toMap()
        slots.keys.filter { it !in present }.forEach {
            val slot = slots.remove(it) ?: return@forEach
            pads.remove(slot)
            runCatching { motors.remove(slot)?.cancel() }
        }
        present.forEach(::slot)
        if (slots != before) onChange(snapshot())
    }

    private fun slot(device: Int): Int? {
        slots[device]?.let { return it }
        val free = (0..3).firstOrNull { it !in slots.values } ?: return null
        slots[device] = free
        val input = InputDevice.getDevice(device)
        @Suppress("DEPRECATION")
        val motor = input?.vibrator?.takeIf { it.hasVibrator() }
        if (motor != null) motors[free] = motor
        pads[free] = Pad(kind = kind(input), rumble = motor != null)
        return free
    }

    fun onKey(event: KeyEvent, key: Int, unmapped: Boolean): Boolean {
        val slot = slot(event.deviceId) ?: return true
        val pad = pads.getValue(slot)
        val down = event.action == KeyEvent.ACTION_DOWN
        val next = when (key) {
            KeyEvent.KEYCODE_BUTTON_L2 -> pad.copy(leftTriggerClick = down,
                leftTrigger = if (unmapped) pad.leftTrigger else analog(event, pad.leftTrigger, down, LEFT_TRIGGERS))
            KeyEvent.KEYCODE_BUTTON_R2 -> pad.copy(rightTriggerClick = down,
                rightTrigger = if (unmapped) pad.rightTrigger else analog(event, pad.rightTrigger, down, RIGHT_TRIGGERS))
            TOUCHPAD -> pad.copy(touchpadClick = down)
            else -> {
                // Android turns unused controller buttons into Back or OK.
                val bit = BUTTONS[key] ?: return KeyEvent.isGamepadButton(key)
                pad.copy(buttons = if (down) pad.buttons or bit else pad.buttons and bit.inv())
            }
        }
        update(slot, next)
        return true
    }

    /** A controller with analog triggers also sends them as on/off buttons. */
    private fun analog(event: KeyEvent, value: Int, down: Boolean, axes: IntArray): Int =
        if (axes.any { event.device.getMotionRange(it) != null }) value else if (down) 255 else 0

    fun onMotion(event: MotionEvent): Boolean {
        if (event.action != MotionEvent.ACTION_MOVE || !event.isFromSource(InputDevice.SOURCE_JOYSTICK) ||
            event.device?.let(::isGamepad) != true) return false
        val slot = slot(event.deviceId) ?: return true
        var buttons = pads.getValue(slot).buttons
        if (event.device.getMotionRange(MotionEvent.AXIS_HAT_X) != null) {
            val x = event.getAxisValue(MotionEvent.AXIS_HAT_X)
            val y = event.getAxisValue(MotionEvent.AXIS_HAT_Y)
            buttons = buttons and 0xf.inv()
            if (y < -0.5f) buttons = buttons or 1
            if (y > 0.5f) buttons = buttons or 2
            if (x < -0.5f) buttons = buttons or 4
            if (x > 0.5f) buttons = buttons or 8
        }
        fun trigger(axes: IntArray) =
            (axes.maxOf { event.getAxisValue(it) }.coerceIn(0f, 1f) * 255).roundToInt()
        // Without a layout, the triggers rest at -1 on axes meant for a stick.
        fun rawTrigger(axis: Int) = ((event.getAxisValue(axis) + 1) / 2 * 255).roundToInt().coerceIn(0, 255)
        val unmapped = isUnmapped(event.device)
        update(slot, pads.getValue(slot).copy(
            buttons = buttons,
            leftTrigger = if (unmapped) rawTrigger(MotionEvent.AXIS_RX) else trigger(LEFT_TRIGGERS),
            rightTrigger = if (unmapped) rawTrigger(MotionEvent.AXIS_RY) else trigger(RIGHT_TRIGGERS),
            leftX = stick(event.getAxisValue(MotionEvent.AXIS_X)),
            leftY = stick(-event.getAxisValue(MotionEvent.AXIS_Y)),
            rightX = stick(event.getAxisValue(MotionEvent.AXIS_Z)),
            rightY = stick(-event.getAxisValue(MotionEvent.AXIS_RZ)),
        ))
        return true
    }

    private fun update(slot: Int, pad: Pad) {
        if (pads.put(slot, pad) != pad) onChange(snapshot())
    }

    companion object {
        fun mappedKey(code: Int, unmapped: Boolean) = if (unmapped) SONY_KEYS[code] ?: code else code

        fun navigationKey(key: Int) = when (key) {
            KeyEvent.KEYCODE_BUTTON_A -> KeyEvent.KEYCODE_DPAD_CENTER
            KeyEvent.KEYCODE_BUTTON_B -> KeyEvent.KEYCODE_BACK
            else -> key
        }

        private val LEFT_TRIGGERS = intArrayOf(MotionEvent.AXIS_LTRIGGER, MotionEvent.AXIS_BRAKE)
        private val RIGHT_TRIGGERS = intArrayOf(MotionEvent.AXIS_RTRIGGER, MotionEvent.AXIS_GAS)
        private val BUTTONS = mapOf(
            KeyEvent.KEYCODE_DPAD_UP to 0x0001, KeyEvent.KEYCODE_DPAD_DOWN to 0x0002,
            KeyEvent.KEYCODE_DPAD_LEFT to 0x0004, KeyEvent.KEYCODE_DPAD_RIGHT to 0x0008,
            KeyEvent.KEYCODE_BUTTON_START to 0x0010, KeyEvent.KEYCODE_MENU to 0x0010,
            KeyEvent.KEYCODE_BUTTON_THUMBL to 0x0040, KeyEvent.KEYCODE_BUTTON_THUMBR to 0x0080,
            KeyEvent.KEYCODE_BUTTON_L1 to 0x0100, KeyEvent.KEYCODE_BUTTON_R1 to 0x0200,
            KeyEvent.KEYCODE_BUTTON_MODE to 0x0400,
            KeyEvent.KEYCODE_BUTTON_A to 0x1000, KeyEvent.KEYCODE_BUTTON_B to 0x2000,
            KeyEvent.KEYCODE_BUTTON_X to 0x4000, KeyEvent.KEYCODE_BUTTON_Y to 0x8000,
        )

        private const val TOUCHPAD = KeyEvent.KEYCODE_BUTTON_1

        /** What each key means when Android has no layout for a Sony controller. */
        internal val SONY_KEYS = mapOf(
            KeyEvent.KEYCODE_BUTTON_A to KeyEvent.KEYCODE_BUTTON_X,
            KeyEvent.KEYCODE_BUTTON_B to KeyEvent.KEYCODE_BUTTON_A,
            KeyEvent.KEYCODE_BUTTON_C to KeyEvent.KEYCODE_BUTTON_B,
            KeyEvent.KEYCODE_BUTTON_X to KeyEvent.KEYCODE_BUTTON_Y,
            KeyEvent.KEYCODE_BUTTON_Y to KeyEvent.KEYCODE_BUTTON_L1,
            KeyEvent.KEYCODE_BUTTON_Z to KeyEvent.KEYCODE_BUTTON_R1,
            KeyEvent.KEYCODE_BUTTON_L1 to KeyEvent.KEYCODE_BUTTON_L2,
            KeyEvent.KEYCODE_BUTTON_R1 to KeyEvent.KEYCODE_BUTTON_R2,
            KeyEvent.KEYCODE_BUTTON_L2 to KeyEvent.KEYCODE_BUTTON_SELECT,
            KeyEvent.KEYCODE_BUTTON_R2 to KeyEvent.KEYCODE_BUTTON_START,
            KeyEvent.KEYCODE_BUTTON_SELECT to KeyEvent.KEYCODE_BUTTON_THUMBL,
            KeyEvent.KEYCODE_BUTTON_START to KeyEvent.KEYCODE_BUTTON_THUMBR,
            KeyEvent.KEYCODE_BUTTON_THUMBL to TOUCHPAD,
        )

        /** Android 11 has no DualSense layout. No mapped controller has C and Z. */
        fun isUnmapped(device: InputDevice): Boolean =
            device.vendorId == SONY &&
                device.hasKeys(KeyEvent.KEYCODE_BUTTON_C, KeyEvent.KEYCODE_BUTTON_Z).all { it }

        private const val SONY = 0x054c

        private fun kind(device: InputDevice?): Int = when {
            device?.vendorId != SONY -> Pad.XBOX
            device.productId == 0x0ce6 || device.productId == 0x0df2 -> Pad.DUALSENSE
            else -> Pad.DUALSHOCK_4
        }

        /** TV remotes can claim to be gamepads, but they have no sticks. */
        fun isGamepad(device: InputDevice): Boolean =
            !device.isVirtual && device.supportsSource(InputDevice.SOURCE_JOYSTICK) &&
                device.getMotionRange(MotionEvent.AXIS_X, InputDevice.SOURCE_JOYSTICK) != null

        fun stick(value: Float): Int {
            // Resting sticks report small values. The game applies its own dead zone.
            if (abs(value) < 0.02f) return 0
            return (value.coerceIn(-1f, 1f) * 32767).roundToInt()
        }
    }
}
