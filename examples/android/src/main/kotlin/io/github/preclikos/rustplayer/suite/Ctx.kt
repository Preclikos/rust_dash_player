package io.github.preclikos.rustplayer.suite

import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.Rect
import android.os.Build
import android.view.PixelCopy
import io.github.preclikos.rustplayer.RustPlayer
import org.json.JSONArray
import org.json.JSONObject
import kotlin.math.abs
import kotlin.math.max

fun JSONArray?.objs(): List<JSONObject> =
    if (this == null) emptyList() else (0 until length()).mapNotNull { optJSONObject(it) }

/** Opaque-ish pixels on the subtitle overlay: count, bbox (overlay px) and mean text colour. */
class Ink(val count: Int, val bbox: IntArray?, val rgb: IntArray?, val code: Int) {
    /** PixelCopy found no buffer: nothing was ever drawn on the overlay. */
    val noData: Boolean get() = code == PixelCopy.ERROR_SOURCE_NO_DATA
    /** PixelCopy itself failed (not "nothing drawn"). */
    val failed: Boolean get() = code != PixelCopy.SUCCESS && code != PixelCopy.ERROR_SOURCE_NO_DATA
    fun toJson(): JSONObject = JSONObject().put("count", count).put("code", code)
        .put("bbox", bbox?.let { JSONArray(it.toList()) }).put("rgb", rgb?.let { JSONArray(it.toList()) })
}

/**
 * What a scenario body sees: metric/check/skip like the web TV suite plus
 * blocking helpers over [PlayerRig]. Bodies run on the runner thread.
 */
class Ctx(val rig: PlayerRig, val host: SuiteHost, val cfg: SuiteConfig, val result: Result, val since: Int) {
    var failed: String? = null

    fun metric(k: String, v: Any?) { synchronized(result.metrics) { result.metrics[k] = v } }
    fun check(ok: Boolean, reason: String) { if (!ok && failed == null) failed = reason }
    fun check(ok: Boolean, reason: () -> String) { if (!ok && failed == null) failed = reason() }
    fun skip(reason: String): Nothing = throw SkipException(reason)
    fun sleep(ms: Long) { Thread.sleep(ms) }
    fun now() = rig.now()

    // ---- player session -------------------------------------------------------

    fun start(o: StartOpts = StartOpts()) = rig.start(o)

    fun waitType(type: String, timeoutMs: Long = 20_000, since: Int = rig.sessionStart) = rig.waitType(type, timeoutMs, since)
    fun waitEvent(timeoutMs: Long, since: Int = rig.sessionStart, pred: (Ev) -> Boolean) = rig.waitEvent(timeoutMs, since, pred)

    /** Starts, waits for the first frame, records the time to first frame. */
    fun startAndPlay(o: StartOpts = StartOpts()): Ev? {
        start(o)
        val playing = waitType("playing", 20_000)
        metric("ttffMs", playing?.let { it.t - rig.startedAt })
        check(playing != null, "no \"playing\" within 20 s")
        return playing
    }

    fun pos(): Long = rig.posMs()
    fun dbg(): JSONObject = rig.debug()
    fun videoH(): Int = dbg().optJSONObject("video")?.optInt("height") ?: 0
    fun stalls(since: Int = this.since): Int = rig.count("buffering", "stall", since)

    fun videos(): List<JSONObject> = rig.tracks?.optJSONArray("video").objs()
    fun audios(): List<JSONObject> = rig.tracks?.optJSONArray("audio").objs()
    fun texts(): List<JSONObject> = rig.tracks?.optJSONArray("text").objs()
    fun findVideo(pred: (JSONObject) -> Boolean): JSONObject? = videos().firstOrNull(pred)
    fun isSdr(v: JSONObject) = !v.optBoolean("dolbyVision") && !v.optBoolean("hdr10")

    fun <T> ui(b: () -> T): T = rig.ui(b)
    fun player(): RustPlayer = rig.player ?: throw IllegalStateException("no player")

    fun selectText(t: JSONObject) = ui { player().selectSubtitle(t.getInt("adapt"), t.getInt("repr")) }
    fun selectAudio(t: JSONObject) = ui { player().selectAudio(t.getInt("adapt"), t.getInt("repr")) }

    /** Waits until playback is audible near [target] and moving; ms taken, or null. */
    fun awaitPlayingNear(target: Long, timeoutMs: Long, tol: Long = 1_500): Pair<Long, Long>? {
        val t0 = now()
        while (now() - t0 <= timeoutMs) {
            val c = rig.clock() ?: return null
            val elapsed = now() - t0
            if (c.advancing && c.positionMs >= target - tol && c.positionMs <= target + tol + elapsed) {
                val first = c.positionMs
                Thread.sleep(300)
                val c2 = rig.clock() ?: return null
                if (c2.positionMs > first) return elapsed to first
            }
            Thread.sleep(50)
        }
        return null
    }

    fun seekLatency(name: String, target: Long, landTol: Long = 3_000) {
        ui { player().seekTo(target) }
        val r = awaitPlayingNear(target, 15_000, landTol)
        metric(name + "LatencyMs", r?.first)
        metric(name + "LandedMs", r?.second)
        check(r != null, "$name: playback did not resume near $target within 15 s")
        if (r != null) check(abs(r.second - target) < landTol, "$name: landed ${r.second} ms for target $target")
    }

    fun switchVideo(name: String, rep: JSONObject, soft: Boolean = false) {
        val mark = rig.mark()
        val before = videoH()
        val t0 = now()
        ui { if (soft) player().selectVideoSoft(rep.getInt("adapt"), rep.getInt("repr")) else player().selectVideo(rep.getInt("adapt"), rep.getInt("repr")) }
        val id = rep.getInt("id")
        var ok = false
        while (now() - t0 < 15_000 && !ok) {
            ok = rig.eventsSince(mark).any { it.type == "track_changed" && it.str("kind") == "video" && it.int("representation_id") == id } ||
                dbg().optJSONObject("video")?.optInt("representation", -1) == id
            if (!ok) Thread.sleep(100)
        }
        val adv = if (ok) rig.waitAdvance(pos() - 1000, 15_000) else null
        metric(name + "LatencyMs", if (ok && adv != null) now() - t0 else null)
        metric(name + "Height", "${videoH()} (was $before)")
        check(ok && adv != null, "$name: switch to ${rep.optInt("height")}p did not play within 15 s")
        if (soft) {
            val buffering = rig.count("buffering", null, mark)
            metric(name + "BufferingEvents", buffering)
            check(buffering == 0, "$name: soft switch emitted $buffering buffering event(s)")
        }
    }

    fun untilPos(ms: Long, timeoutMs: Long): Boolean {
        val t0 = now()
        while (now() - t0 <= timeoutMs) {
            if (rig.player == null) return false
            if (pos() >= ms) return true
            Thread.sleep(50)
        }
        return false
    }

    // ---- subtitle overlay ink (PixelCopy) -----------------------------------------

    /** Ink on the overlay (whole surface, or only its bottom 30 % when [bottomOnly]). */
    fun ink(bottomOnly: Boolean = false): Ink {
        val sz = host.overlaySize()
        val w = max(1, sz[0]); val h = max(1, sz[1])
        val y0 = if (bottomOnly) (h * 0.7).toInt() else 0
        val srcH = h - y0
        val scale = if (bottomOnly) 4 else 2
        val dw = max(1, w / scale); val dh = max(1, srcH / scale)
        val (code, bmp) = host.copyOverlay(Rect(0, y0, w, h), dw, dh)
        if (code != PixelCopy.SUCCESS || bmp == null) return Ink(0, null, null, code)
        val px = IntArray(dw * dh)
        bmp.getPixels(px, 0, dw, 0, 0, dw, dh)
        bmp.recycle()
        var n = 0; var x0 = dw; var yy0 = dh; var x1 = -1; var y1 = -1
        var sr = 0L; var sg = 0L; var sb = 0L; var nf = 0
        for (y in 0 until dh) for (x in 0 until dw) {
            val c = px[y * dw + x]
            val a = Color.alpha(c)
            if (a > 60) {
                n++
                if (x < x0) x0 = x; if (y < yy0) yy0 = y; if (x > x1) x1 = x; if (y > y1) y1 = y
                if (a > 200 && max(Color.red(c), max(Color.green(c), Color.blue(c))) > 128) {
                    sr += Color.red(c); sg += Color.green(c); sb += Color.blue(c); nf++
                }
            }
        }
        if (n == 0) return Ink(0, null, null, code)
        val bbox = intArrayOf(x0 * scale, y0 + yy0 * scale, (x1 + 1) * scale, y0 + (y1 + 1) * scale)
        val rgb = if (nf > 0) intArrayOf((sr / nf).toInt(), (sg / nf).toInt(), (sb / nf).toInt()) else null
        return Ink(n, bbox, rgb, code)
    }

    /** From media position [fromMs], polls until the bottom band's ink is [want]; (pos, wallMs) or null. */
    fun inkEdge(fromMs: Long, want: Boolean, timeoutMs: Long): Pair<Long, Long>? {
        var t0 = -1L
        while (rig.player != null) {
            val p = pos()
            if (p >= fromMs) {
                if (t0 < 0) t0 = now()
                if ((ink(true).count > 0) == want) return p to (now() - t0)
                if (now() - t0 > timeoutMs) return null
            } else {
                Thread.sleep(20)
            }
        }
        return null
    }

    /** Skip the scenario when PixelCopy cannot read the overlay at all. */
    fun requireOverlayCapture() {
        if (Build.VERSION.SDK_INT < 24) skip("PixelCopy needs API 24")
        val k = ink()
        if (k.failed) skip("PixelCopy of the subtitle overlay failed (code ${k.code}) on this device")
    }

    /** The main 60 s clip is what the cue timings and seek targets assume. */
    fun requireMainClip() {
        val d = rig.tracks?.optLong("durationMs") ?: 0L
        if (d !in 55_000L..65_000L) skip("needs the 60 s test clip (stream duration is $d ms)")
    }
}
