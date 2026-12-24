package ai.nanoctl.tv

import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import kotlin.math.abs
import kotlin.math.roundToInt

/** Turns Android controller events into XInput state. Runs on the main thread. */
class Gamepads(private val onChange: (Map<Int, Pad>) -> Unit) {
    private val slots = HashMap<Int, Int>()
    private val pads = HashMap<Int, Pad>()

    fun snapshot(): Map<Int, Pad> = HashMap(pads)

    /** Shows connected controllers to the PC before their first button press. */
    fun refresh() {
        val present = InputDevice.getDeviceIds().filter { InputDevice.getDevice(it)?.let(::isGamepad) == true }
        val before = pads.keys.toSet()
        slots.keys.filter { it !in present }.forEach { pads.remove(slots.remove(it)) }
        present.forEach(::slot)
        if (pads.keys != before) onChange(snapshot())
    }

    private fun slot(device: Int): Int? {
        slots[device]?.let { return it }
        val free = (0..3).firstOrNull { it !in slots.values } ?: return null
        slots[device] = free
        pads[free] = Pad()
        return free
    }

    fun onKey(event: KeyEvent): Boolean {
        if (event.device?.let(::isGamepad) != true) return false
        val slot = slot(event.deviceId) ?: return true
        val pad = pads.getValue(slot)
        val down = event.action == KeyEvent.ACTION_DOWN
        val next = when (event.keyCode) {
            KeyEvent.KEYCODE_BUTTON_L2 -> pad.copy(leftTrigger = analog(event, pad.leftTrigger, down, LEFT_TRIGGERS))
            KeyEvent.KEYCODE_BUTTON_R2 -> pad.copy(rightTrigger = analog(event, pad.rightTrigger, down, RIGHT_TRIGGERS))
            else -> {
                val bit = BUTTONS[event.keyCode] ?: return false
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
        if (event.action != MotionEvent.ACTION_MOVE || event.device?.let(::isGamepad) != true) return false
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
        update(slot, Pad(
            buttons, trigger(LEFT_TRIGGERS), trigger(RIGHT_TRIGGERS),
            stick(event.getAxisValue(MotionEvent.AXIS_X)), stick(-event.getAxisValue(MotionEvent.AXIS_Y)),
            stick(event.getAxisValue(MotionEvent.AXIS_Z)), stick(-event.getAxisValue(MotionEvent.AXIS_RZ)),
        ))
        return true
    }

    private fun update(slot: Int, pad: Pad) {
        if (pads.put(slot, pad) != pad) onChange(snapshot())
    }

    companion object {
        private val LEFT_TRIGGERS = intArrayOf(MotionEvent.AXIS_LTRIGGER, MotionEvent.AXIS_BRAKE)
        private val RIGHT_TRIGGERS = intArrayOf(MotionEvent.AXIS_RTRIGGER, MotionEvent.AXIS_GAS)
        private val BUTTONS = mapOf(
            KeyEvent.KEYCODE_DPAD_UP to 0x0001, KeyEvent.KEYCODE_DPAD_DOWN to 0x0002,
            KeyEvent.KEYCODE_DPAD_LEFT to 0x0004, KeyEvent.KEYCODE_DPAD_RIGHT to 0x0008,
            KeyEvent.KEYCODE_BUTTON_START to 0x0010, KeyEvent.KEYCODE_MENU to 0x0010,
            KeyEvent.KEYCODE_BUTTON_SELECT to 0x0020, KeyEvent.KEYCODE_BACK to 0x0020,
            KeyEvent.KEYCODE_BUTTON_THUMBL to 0x0040, KeyEvent.KEYCODE_BUTTON_THUMBR to 0x0080,
            KeyEvent.KEYCODE_BUTTON_L1 to 0x0100, KeyEvent.KEYCODE_BUTTON_R1 to 0x0200,
            KeyEvent.KEYCODE_BUTTON_MODE to 0x0400,
            KeyEvent.KEYCODE_BUTTON_A to 0x1000, KeyEvent.KEYCODE_BUTTON_B to 0x2000,
            KeyEvent.KEYCODE_BUTTON_X to 0x4000, KeyEvent.KEYCODE_BUTTON_Y to 0x8000,
        )

        /** TV remotes can claim to be gamepads, but they have no sticks. */
        fun isGamepad(device: InputDevice): Boolean =
            !device.isVirtual && device.supportsSource(InputDevice.SOURCE_JOYSTICK) &&
                device.getMotionRange(MotionEvent.AXIS_X) != null

        fun stick(value: Float): Int {
            // Resting sticks report small values. The game applies its own dead zone.
            if (abs(value) < 0.02f) return 0
            return (value.coerceIn(-1f, 1f) * 32767).roundToInt()
        }
    }
}
