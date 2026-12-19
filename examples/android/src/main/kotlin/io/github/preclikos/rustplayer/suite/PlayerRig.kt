package io.github.preclikos.rustplayer.suite

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import io.github.preclikos.rustplayer.RustPlayer
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/** One bridge event: arrival time (elapsedRealtime ms) + parsed JSON. */
class Ev(val t: Long, val type: String, val json: JSONObject) {
    fun str(k: String): String = json.optString(k)
    fun int(k: String): Int = json.optInt(k)
}

/** Everything a scenario can ask of one player session at start. */
class StartOpts(
    val url: String? = null,
    val startPositionMs: Long? = null,
    val startFraction: Float? = null,
    val startPaused: Boolean = false,
    val passthrough: Boolean? = null,
    val autoSubtitle: Boolean = true,
    val audioLang: String? = null,
    val bufferMaxSecs: Int = 0,
    val outageSecs: Int = 0,
    val abrProfile: String? = null,
    val wrappedLicence: Boolean = false,
    /** Runs on the main thread inside the `tracks_ready` event, i.e. before the first frame. */
    val onTracks: ((RustPlayer, JSONObject) -> Unit)? = null,
)

/**
 * One RustPlayer session at a time, plus the event log the scenarios wait on.
 * Scenarios run on a worker thread; every player call is marshalled to the
 * main thread (where the demo app makes them), events are recorded in order.
 */
class PlayerRig(private val host: SuiteHost, val config: SuiteConfig) {
    private val main = Handler(Looper.getMainLooper())
    private val lk = ReentrantLock()
    private val cond = lk.newCondition()
    private val events = ArrayList<Ev>()

    @Volatile var player: RustPlayer? = null
        private set
    @Volatile var tracks: JSONObject? = null
        private set
    @Volatile var lastStats: JSONObject? = null
        private set
    @Volatile var provider: SuiteProvider = SuiteProvider(config.extraKeys)
        private set
    @Volatile var sessionStart = 0
        private set
    @Volatile var startedAt = 0L
        private set
    @Volatile var manifestUrl: String = config.mainUrl
        private set
    @Volatile private var onTracks: ((RustPlayer, JSONObject) -> Unit)? = null

    fun now(): Long = SystemClock.elapsedRealtime()

    /** Runs [block] on the main thread and returns its value. */
    fun <T> ui(block: () -> T): T {
        if (Looper.myLooper() == Looper.getMainLooper()) return block()
        var out: Any? = null
        var err: Throwable? = null
        val latch = CountDownLatch(1)
        main.post {
            try { out = block() } catch (t: Throwable) { err = t } finally { latch.countDown() }
        }
        if (!latch.await(60, TimeUnit.SECONDS)) throw AbortException("main thread did not answer within 60 s")
        err?.let { throw it }
        @Suppress("UNCHECKED_CAST")
        return out as T
    }

    // ---- session lifecycle ---------------------------------------------------

    fun start(o: StartOpts): SuiteProvider {
        release()
        if (!host.waitSurfaces(8_000)) throw IllegalStateException("surfaces not available (app not in the foreground?)")
        val prov = SuiteProvider(config.extraKeys, useKeys = !o.wrappedLicence)
        provider = prov
        val url = o.url ?: config.mainUrl
        manifestUrl = url
        onTracks = o.onTracks
        ui {
            val p = RustPlayer(host.activity)
            p.listener = Listener()
            lk.withLock { sessionStart = events.size }
            tracks = null
            lastStats = null
            startedAt = SystemClock.elapsedRealtime()
            player = p
            val sz = host.overlaySize()
            p.start(
                overlay = host.overlaySurface()!!,
                video = host.videoSurface(),
                width = sz[0], height = sz[1],
                displayHdrTypes = host.displayHdrTypes(),
                manifestUrl = url,
                provider = prov,
                startFraction = o.startFraction,
                audioPassthrough = o.passthrough,
                autoSelectSubtitle = o.autoSubtitle,
                preferredAudioLang = o.audioLang,
                startPositionMs = o.startPositionMs,
                startPaused = o.startPaused,
            )
            o.abrProfile?.let { p.setAbrVideoProfile(it) }
            if (o.bufferMaxSecs > 0 || o.outageSecs > 0) p.setBufferConfig(maxSecs = o.bufferMaxSecs, outageSecs = o.outageSecs)
            if (o.wrappedLicence) {
                val ok = p.setWrappedLicence(config.licenceUrl ?: "", config.licenceSecret ?: "", config.licenceSecretId)
                Log.i(LOG_TAG, "wrapped licence accepted=$ok")
            }
        }
        return prov
    }

    fun release() {
        val p = player ?: return
        ui {
            p.listener = null
            p.release()
            player = null
        }
        lk.withLock { cond.signalAll() }
    }

    private inner class Listener : RustPlayer.Listener {
        override fun onVideoSize(width: Int, height: Int) = host.onVideoSize(width, height)
        override fun onRawEvent(json: String) {
            val o = try { JSONObject(json) } catch (e: Exception) { return }
            val type = o.optString("type")
            if (type == "position") return
            val p = player
            if (type == "stats") lastStats = o
            if (type == "tracks_ready" && p != null) {
                val t = try { JSONObject(p.tracksJson()) } catch (e: Exception) { null }
                tracks = t
                if (t != null) {
                    try { onTracks?.invoke(p, t) } catch (e: Exception) { Log.w(LOG_TAG, "onTracks hook: $e") }
                }
            }
            if (type == "error") Log.i(LOG_TAG, "error event $json")
            lk.withLock {
                events.add(Ev(SystemClock.elapsedRealtime(), type, o))
                cond.signalAll()
            }
        }
    }

    // ---- event waits ---------------------------------------------------------

    /** Index to pass as `since` to see only events from now on. */
    fun mark(): Int = lk.withLock { events.size }

    fun waitEvent(timeoutMs: Long, since: Int = sessionStart, pred: (Ev) -> Boolean): Ev? {
        val deadline = SystemClock.elapsedRealtime() + timeoutMs
        var i = since
        lk.withLock {
            while (true) {
                while (i < events.size) {
                    val e = events[i++]
                    if (pred(e)) return e
                }
                val left = deadline - SystemClock.elapsedRealtime()
                if (left <= 0) return null
                cond.await(left, TimeUnit.MILLISECONDS)
            }
        }
    }

    fun waitType(type: String, timeoutMs: Long, since: Int = sessionStart): Ev? =
        waitEvent(timeoutMs, since) { it.type == type }

    fun eventsSince(since: Int = sessionStart): List<Ev> = lk.withLock { events.subList(since.coerceAtMost(events.size), events.size).toList() }

    fun count(type: String, reason: String? = null, since: Int = sessionStart): Int =
        eventsSince(since).count { it.type == type && (reason == null || it.str("reason") == reason) }

    // ---- player reads --------------------------------------------------------

    fun posMs(): Long = ui { player?.positionMs ?: 0L }
    fun durMs(): Long = ui { player?.durationMs ?: 0L }
    fun clock(): RustPlayer.ClockPosition? = ui { player?.clockPosition() }

    fun debug(): JSONObject = try { JSONObject(ui { player?.debugJson() ?: "{}" }) } catch (e: Exception) { JSONObject() }

    /** Resolves when the audible clock moves past [from] + 150 ms; ms taken, or null on timeout. */
    fun waitAdvance(from: Long, timeoutMs: Long): Long? {
        val t0 = now()
        while (now() - t0 <= timeoutMs) {
            val c = clock() ?: return null
            if (c.advancing && c.positionMs > from + 150) return now() - t0
            Thread.sleep(50)
        }
        return null
    }

    /** Recorded events since the session start, as JSON for the report (position/stats excluded). */
    fun eventLog(since: Int, t0: Long, limit: Int = 120): JSONArray {
        val arr = JSONArray()
        for (e in eventsSince(since).asSequence().filter { it.type != "stats" }.take(limit)) {
            arr.put(JSONObject().put("t", e.t - t0).put("e", e.json))
        }
        return arr
    }

    fun errors(since: Int): List<Ev> = eventsSince(since).filter { it.type == "error" }
}
