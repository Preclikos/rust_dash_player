package io.github.preclikos.rustplayer.suite

import android.app.ActivityManager
import android.app.UiModeManager
import android.content.Context
import android.content.res.Configuration
import android.os.Build
import android.os.SystemClock
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.Timer
import java.util.TimerTask

/** Runs scenarios one after another on a worker thread and writes the JSON report. */
class SuiteRunner(
    private val host: SuiteHost,
    private val rig: PlayerRig,
    private val cfg: SuiteConfig,
    private val reportDir: File,
    private val onUpdate: () -> Unit,
) {
    @Volatile private var cancelled = false
    @Volatile private var worker: Thread? = null

    val running: Boolean get() = worker?.isAlive == true
    @Volatile var lastReportPath: String? = null
        private set

    fun cancel() {
        cancelled = true
        worker?.interrupt()
    }

    fun start(list: List<Scenario>, results: Map<String, Result>, onDone: () -> Unit) {
        if (running) return
        cancelled = false
        val t = Thread({
            try {
                runAll(list, results)
            } finally {
                rig.release()
                onDone()
            }
        }, "suite-runner")
        worker = t
        t.start()
    }

    private fun runAll(list: List<Scenario>, results: Map<String, Result>) {
        val runStamp = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US).format(Date())
        val file = File(reportDir, "report-$runStamp.json")
        reportDir.mkdirs()
        for (s in list) results[s.id]?.apply { status = Status.PENDING; reason = null; metrics.clear() }
        onUpdate()
        Log.i(LOG_TAG, "RUN ${list.size} scenarios: ${list.joinToString(",") { it.id }}")
        val done = ArrayList<Result>()
        for (s in list) {
            if (cancelled) break
            val r = results[s.id] ?: continue
            runOne(s, r)
            done.add(r)
            writeReport(file, done, finished = false)
        }
        writeReport(file, done, finished = true)
        val pass = done.count { it.status == Status.PASS }
        val fail = done.count { it.status == Status.FAIL }
        val skip = done.count { it.status == Status.SKIP }
        Log.i(LOG_TAG, "SUMMARY pass=$pass fail=$fail skip=$skip${if (cancelled) " (cancelled)" else ""}")
        Log.i(LOG_TAG, "REPORT ${file.absolutePath}")
        lastReportPath = file.absolutePath
        onUpdate()
    }

    private fun runOne(s: Scenario, r: Result) {
        r.status = Status.RUNNING
        r.reason = null
        onUpdate()
        val since = rig.mark()
        val ctx = Ctx(rig, host, cfg, r, since)
        val t0 = SystemClock.elapsedRealtime()
        val me = Thread.currentThread()
        val timedOut = java.util.concurrent.atomic.AtomicBoolean(false)
        val wd = Timer("suite-watchdog", true)
        wd.schedule(object : TimerTask() {
            override fun run() { timedOut.set(true); me.interrupt() }
        }, s.timeoutMs)
        var skipped: String? = null
        var failed: String? = null
        try {
            s.run(ctx)
        } catch (e: SkipException) {
            skipped = e.reason
        } catch (e: InterruptedException) {
            failed = if (timedOut.get()) "scenario timed out (${s.timeoutMs / 1000} s)" else "cancelled"
        } catch (e: AbortException) {
            failed = e.why
        } catch (e: Throwable) {
            failed = "exception: ${e.javaClass.simpleName}: ${e.message}"
            Log.w(LOG_TAG, "scenario ${s.id} threw", e)
        }
        wd.cancel()
        Thread.interrupted()
        failed = failed ?: ctx.failed
        r.durationMs = SystemClock.elapsedRealtime() - t0
        try {
            r.events = rig.eventLog(since, t0)
            val errs = rig.errors(since)
            r.errors = JSONArray(errs.map { it.json })
            r.debug = compactDebug()
            if (failed == null && skipped == null && errs.isNotEmpty() && !s.expectsError) {
                failed = "error event: ${errs[0].str("kind")} ${errs[0].str("detail")}"
            }
        } catch (e: Throwable) {
            Log.w(LOG_TAG, "result collection failed: $e")
        }
        if (cancelled && skipped == null) {
            r.status = Status.SKIP
            r.reason = "cancelled by user"
        } else if (skipped != null) {
            r.status = Status.SKIP
            r.reason = skipped
        } else if (failed != null) {
            r.status = Status.FAIL
            r.reason = failed
        } else {
            r.status = Status.PASS
        }
        Log.i(LOG_TAG, "RESULT ${s.id} ${r.status} ${r.durationMs}ms${r.reason?.let { " - $it" } ?: ""}")
        onUpdate()
        try { rig.release() } catch (e: Throwable) { Log.w(LOG_TAG, "release: $e") }
        try { Thread.sleep(800) } catch (e: InterruptedException) { /* cancel */ }
    }

    private fun compactDebug(): JSONObject? {
        if (rig.player == null) return null
        val d = rig.debug()
        val v = d.optJSONObject("video")
        val a = d.optJSONObject("audio")
        return JSONObject()
            .put("state", d.optString("state"))
            .put("decoder", v?.optString("decoder"))
            .put("videoOutput", v?.optString("output"))
            .put("videoCodec", v?.optString("codec"))
            .put("size", "${v?.optInt("width")}x${v?.optInt("height")}")
            .put("framesDecoded", v?.optLong("frames_decoded"))
            .put("framesDropped", v?.optLong("frames_dropped"))
            .put("framesLate", v?.optLong("frames_late"))
            .put("audioCodec", a?.optString("codec"))
            .put("audioPassthrough", a?.optBoolean("passthrough"))
            .put("audioOutput", a?.optString("output"))
            .put("session", d.optJSONObject("session"))
    }

    private fun writeReport(file: File, done: List<Result>, finished: Boolean) {
        try {
            val o = JSONObject()
            o.put("schema", 1)
            o.put("finished", finished)
            o.put("runId", SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ssZ", Locale.US).format(Date()))
            o.put("device", deviceInfo(host))
            o.put("config", cfg.source)
            o.put("mainStream", cfg.mainUrl)
            val arr = JSONArray()
            val sum = JSONObject().put("pass", 0).put("fail", 0).put("skip", 0)
            for (r in done) {
                val j = JSONObject()
                    .put("id", r.id).put("name", r.name).put("status", r.status.name.lowercase())
                    .put("reason", r.reason).put("durationMs", r.durationMs)
                synchronized(r.metrics) { j.put("metrics", JSONObject(r.metrics as Map<*, *>)) }
                j.put("debug", r.debug).put("errors", r.errors).put("events", r.events)
                arr.put(j)
                val key = r.status.name.lowercase()
                if (sum.has(key)) sum.put(key, sum.getInt(key) + 1)
            }
            o.put("scenarios", arr)
            o.put("summary", sum)
            val text = o.toString(2)
            file.writeText(text)
            File(file.parentFile, "latest.json").writeText(text)
        } catch (e: Throwable) {
            Log.w(LOG_TAG, "report write failed: $e")
        }
    }

    companion object {
        fun deviceInfo(host: SuiteHost): JSONObject {
            val ctx = host.activity
            val o = JSONObject()
            o.put("manufacturer", Build.MANUFACTURER).put("model", Build.MODEL).put("device", Build.DEVICE)
            o.put("brand", Build.BRAND).put("product", Build.PRODUCT)
            o.put("hardware", Build.HARDWARE).put("board", Build.BOARD)
            if (Build.VERSION.SDK_INT >= 31) o.put("soc", "${Build.SOC_MANUFACTURER} ${Build.SOC_MODEL}") else o.put("soc", Build.HARDWARE)
            o.put("androidRelease", Build.VERSION.RELEASE).put("sdk", Build.VERSION.SDK_INT)
            o.put("abis", JSONArray(Build.SUPPORTED_ABIS.toList()))
            val ui = ctx.getSystemService(Context.UI_MODE_SERVICE) as? UiModeManager
            o.put("tv", ui?.currentModeType == Configuration.UI_MODE_TYPE_TELEVISION)
            val am = ctx.getSystemService(Context.ACTIVITY_SERVICE) as ActivityManager
            val mi = ActivityManager.MemoryInfo()
            am.getMemoryInfo(mi)
            o.put("totalMemMb", mi.totalMem / 1048576).put("lowRam", am.isLowRamDevice)
            @Suppress("DEPRECATION")
            val d = ctx.windowManager.defaultDisplay
            o.put("displayRefreshHz", d.refreshRate)
            o.put("displayHdrMask", host.displayHdrTypes())
            val sz = host.overlaySize()
            o.put("surfaceSize", "${sz[0]}x${sz[1]}")
            val pi = try { ctx.packageManager.getPackageInfo(ctx.packageName, 0) } catch (e: Exception) { null }
            o.put("appVersion", pi?.versionName)
            // The library exposes no version API; the AAR version is whatever this app was built against.
            o.put("playerVersion", JSONObject.NULL)
            return o
        }
    }
}
