package io.github.preclikos.rustplayer.suite

import android.app.Activity
import android.graphics.Bitmap
import android.graphics.Rect
import android.graphics.RectF
import android.view.Surface
import org.json.JSONArray
import org.json.JSONObject

enum class Status { PENDING, RUNNING, PASS, FAIL, SKIP }

/** AUTO: in the default selection. MANUAL: needs a person. DEBUG: long, opt-in. */
enum class Kind { AUTO, MANUAL, DEBUG }

/** Thrown by [Ctx.skip]; the scenario ends as SKIP with the reason. */
class SkipException(val reason: String) : RuntimeException(reason)

/** The run was stopped (user cancel or scenario timeout) while a scenario waited. */
class AbortException(val why: String) : RuntimeException(why)

class Scenario(
    val id: String,
    val name: String,
    val kind: Kind = Kind.AUTO,
    /** The scenario provokes a fatal error on purpose; error events do not fail it. */
    val expectsError: Boolean = false,
    val timeoutMs: Long = 180_000,
    val run: Ctx.() -> Unit,
)

class Result(val id: String, val name: String) {
    @Volatile var status: Status = Status.PENDING
    @Volatile var reason: String? = null
    @Volatile var durationMs: Long = 0
    val metrics = LinkedHashMap<String, Any?>()
    var errors = JSONArray()
    var events = JSONArray()
    var debug: JSONObject? = null
}

/** What the test Activity offers the test engine (surfaces, screen capture, prompts). */
interface SuiteHost {
    val activity: Activity
    /** Blocks until both surfaces exist (or the timeout passes). */
    fun waitSurfaces(timeoutMs: Long): Boolean
    fun videoSurface(): Surface?
    fun overlaySurface(): Surface?
    /** Overlay surface size in px: (w, h). */
    fun overlaySize(): IntArray
    /** Display HDR bitmask as the player wants it (bit 0 DV, 1 HDR10, 2 HLG, 3 HDR10+). */
    fun displayHdrTypes(): Int
    /** The aspect-fitted picture inside the overlay, in overlay pixels. */
    fun pictureRect(): RectF
    /** PixelCopy of the overlay (subtitle) surface; (code, bitmap). */
    fun copyOverlay(src: Rect?, dstW: Int, dstH: Int): Pair<Int, Bitmap?>
    /** The video plane changed its content size (aspect shaping). */
    fun onVideoSize(w: Int, h: Int)
    /** A banner over the video for manual steps (null = hide). */
    fun prompt(text: String?)
    /** Activity visibility log: (elapsedRealtime ms, visible). */
    fun visibilityLog(): List<Pair<Long, Boolean>>
}
