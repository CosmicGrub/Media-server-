package dev.lumen.player.player

import android.content.Context
import android.content.SharedPreferences

/**
 * Where you were in each file, and whether it is worth going back there.
 *
 * The universal complaint about every product in this category is "I moved my files and lost my
 * watch state", and it happens because they key user data on path. The desktop side answers that
 * with `lumen-identity`: a content-derived sketch that survives rename, move and remount. This is
 * the same idea on the phone, keyed the same way, so a file that moves keeps its position.
 */
class ResumeStore(context: Context) {

    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    /** Where playback got to for this content key, or null if it is unknown or not worth resuming. */
    fun positionFor(key: String, durationMs: Long): Long? {
        val saved = prefs.getLong(posKey(key), -1L)
        if (saved < 0) return null
        return if (shouldResume(saved, durationMs)) saved else null
    }

    fun save(key: String, positionMs: Long, durationMs: Long) {
        // A file watched to the end must not resume at the end — the next time you open it you want
        // it from the top, which is what clearing rather than storing achieves.
        if (isEffectivelyFinished(positionMs, durationMs)) {
            prefs.edit().remove(posKey(key)).apply()
            return
        }
        if (positionMs < MIN_SAVE_MS) return
        prefs.edit().putLong(posKey(key), positionMs).apply()
    }

    fun clear(key: String) {
        prefs.edit().remove(posKey(key)).apply()
    }

    /**
     * The content key for a playable item's Uri, if it has already been computed.
     *
     * Computing a sketch reads three megabytes, which is far too slow to do on the tap that starts
     * playback. Caching it against the Uri makes it a once-per-file cost: the first play of a file
     * has nothing to resume anyway, and every play after that is instant.
     *
     * Keyed by the full Uri string rather than [dev.lumen.player.library.MediaItem.id]: a MediaStore
     * row's id is a real, system-assigned unique number, but an externally-opened file (handed over
     * via `ACTION_VIEW`, with no MediaStore row of its own) has no such id to offer, and synthesizing
     * one by hashing the Uri is not collision-safe -- distinct Uris can and do share a 32-bit Java
     * string hash (`"Aa"` and `"BB"` are the textbook example). Two colliding externally-opened files
     * would otherwise silently share one cache slot and overwrite each other's resume position.
     */
    fun cachedKey(uri: String): String? = prefs.getString(keyCacheName(uri), null)

    fun rememberKey(uri: String, contentKey: String) {
        prefs.edit().putString(keyCacheName(uri), contentKey).apply()
    }

    private fun posKey(key: String) = "pos:$key"
    private fun keyCacheName(uri: String) = "key:$uri"

    companion object {
        private const val PREFS = "lumen.resume"

        /** Below this, there is nothing to come back to. */
        const val MIN_SAVE_MS = 10_000L

        /** Within this of the end, the file counts as watched. */
        const val END_MARGIN_MS = 90_000L

        /** ...or past this fraction of it, for anything short enough that the margin would swallow it. */
        const val END_FRACTION = 0.97

        /**
         * Should a saved position be offered?
         *
         * Deliberately the same rule as `save` uses to discard, so a position that would be thrown
         * away can never also be resumed to. `durationMs <= 0` means the duration is not yet known —
         * resume anyway rather than losing the position to a metadata gap.
         */
        fun shouldResume(positionMs: Long, durationMs: Long): Boolean =
            positionMs >= MIN_SAVE_MS && !isEffectivelyFinished(positionMs, durationMs)

        /**
         * Has this been watched?
         *
         * Two rules, because one is wrong at each end of the range. A ninety-second margin is right
         * for a feature film and would swallow a three-minute clip whole; a 97% fraction is right for
         * the clip and leaves four minutes of a four-hour film counting as unwatched. Both must agree
         * — i.e. the cutoff is the *later* of the two thresholds — or whichever rule is wrong for this
         * duration fires first and swallows the file anyway.
         */
        fun isEffectivelyFinished(positionMs: Long, durationMs: Long): Boolean {
            if (durationMs <= 0) return false
            return positionMs >= maxOf((durationMs - END_MARGIN_MS).toDouble(), durationMs * END_FRACTION)
        }
    }
}
