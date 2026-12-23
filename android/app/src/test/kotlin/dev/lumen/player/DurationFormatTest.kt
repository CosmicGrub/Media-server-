package dev.lumen.player

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * The one clock-duration formatter shared by the library list, the player's seek feedback, and the
 * remote screen -- checked once here rather than three times with three chances to drift, which is
 * exactly how it used to be laid out.
 */
class DurationFormatTest {

    @Test
    fun `durations under an hour omit the hour field`() {
        assertEquals("0:42", formatClockDuration(42_000))
        assertEquals("42:10", formatClockDuration(42 * 60_000 + 10_000))
    }

    @Test
    fun `the hour boundary rolls over rather than showing sixty minutes`() {
        assertEquals("2:05:03", formatClockDuration(2 * 3600_000 + 5 * 60_000 + 3_000))
    }

    @Test
    fun `a negative or zero value is zero, not a special case`() {
        // Unlike MediaLibrary.kt's duration text, this function has no "unknown" concept of its own
        // -- a caller for whom zero means something else handles that itself before calling this.
        assertEquals("0:00", formatClockDuration(0))
        assertEquals("0:00", formatClockDuration(-5))
    }
}
