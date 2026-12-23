package dev.lumen.player

/**
 * `h:mm:ss`, or `m:ss` under an hour -- the one clock-duration convention every screen in this app
 * uses, so a number on the library list reads the same way as one on the player or the remote
 * screen.
 *
 * A negative or zero value is `0:00`. A caller for whom zero means something else entirely --
 * `MediaLibrary.kt`'s duration text, where MediaStore reports 0 for a file it could not probe --
 * handles that distinction itself before calling this; this function only ever renders a clock.
 *
 * A free function over a primitive rather than a method on some richer type, so it unit-tests on a
 * plain JVM with nothing Android-specific to construct first.
 */
internal fun formatClockDuration(ms: Long): String {
    val total = (ms / 1000).coerceAtLeast(0)
    val h = total / 3600
    val m = (total % 3600) / 60
    val s = total % 60
    return if (h > 0) "%d:%02d:%02d".format(h, m, s) else "%d:%02d".format(m, s)
}
