package io.github.preclikos.rustplayer.suite

import android.app.Activity
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.PixelFormat
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.Display
import android.view.Gravity
import android.view.KeyEvent
import android.view.PixelCopy
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.BaseAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.TextView
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * On-device player test suite: a D-pad friendly list of scenarios with
 * checkboxes, live per-test status and a JSON report (see [SuiteRunner]).
 *
 * Launch from the launcher ("Player tests") or from adb:
 *
 *   adb shell am start -n io.github.preclikos.rustplayer.demo/io.github.preclikos.rustplayer.suite.TestSuiteActivity \
 *     --es run all            # or a comma list of scenario ids, e.g. seek,pause_soak
 *     --ez finish true        # leave the app when the run is done (default with --es run)
 *
 * Results: logcat tag `PlayerTests` (one RESULT line per scenario, then
 * SUMMARY and REPORT <path>) and `<external files>/player-tests/latest.json`.
 */
class TestSuiteActivity : Activity(), SuiteHost {

    private val ui = Handler(Looper.getMainLooper())
    private lateinit var cfg: SuiteConfig
    private lateinit var rig: PlayerRig
    private lateinit var runner: SuiteRunner

    private val scenarios = Scenarios.all
    private val results = LinkedHashMap<String, Result>()
    private val checked = HashMap<String, Boolean>()

    private lateinit var videoView: SurfaceView
    private lateinit var overlayView: SurfaceView
    private lateinit var videoFrame: FrameLayout
    private lateinit var videoArea: FrameLayout
    private lateinit var listView: ListView
    private lateinit var adapter: RowAdapter
    private lateinit var runButton: Button
    private lateinit var summary: TextView
    private lateinit var banner: TextView

    @Volatile private var videoSurface: Surface? = null
    @Volatile private var overlaySurface: Surface? = null
    @Volatile private var overlayW = 0
    @Volatile private var overlayH = 0
    private var videoDetached = false
    private var overlayDetached = false
    private val visLog = ArrayList<Pair<Long, Boolean>>()
    private var autoFinish = false

    // ---- SuiteHost -----------------------------------------------------------------

    override val activity: Activity get() = this

    override fun waitSurfaces(timeoutMs: Long): Boolean {
        val end = SystemClock.elapsedRealtime() + timeoutMs
        while (SystemClock.elapsedRealtime() < end) {
            if (videoSurface != null && overlaySurface != null && overlayW > 0) return true
            Thread.sleep(100)
        }
        return videoSurface != null && overlaySurface != null && overlayW > 0
    }

    override fun videoSurface(): Surface? = videoSurface
    override fun overlaySurface(): Surface? = overlaySurface
    override fun overlaySize(): IntArray = intArrayOf(overlayW, overlayH)

    override fun displayHdrTypes(): Int {
        val display: Display? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            display
        } else {
            @Suppress("DEPRECATION")
            windowManager.defaultDisplay
        }
        val caps = display?.hdrCapabilities ?: return 0
        var mask = 0
        for (t in caps.supportedHdrTypes) {
            when (t) {
                Display.HdrCapabilities.HDR_TYPE_DOLBY_VISION -> mask = mask or 1
                Display.HdrCapabilities.HDR_TYPE_HDR10 -> mask = mask or 2
                Display.HdrCapabilities.HDR_TYPE_HLG -> mask = mask or 4
                Display.HdrCapabilities.HDR_TYPE_HDR10_PLUS -> mask = mask or 8
            }
        }
        return mask
    }

    @Volatile private var pic = RectF()
    override fun pictureRect(): RectF = pic

    override fun copyOverlay(src: Rect?, dstW: Int, dstH: Int): Pair<Int, Bitmap?> {
        val bmp = Bitmap.createBitmap(dstW, dstH, Bitmap.Config.ARGB_8888)
        val latch = CountDownLatch(1)
        var code = -1
        ui.post {
            try {
                PixelCopy.request(overlayView, src, bmp, { c -> code = c; latch.countDown() }, ui)
            } catch (e: Exception) {
                Log.w(LOG_TAG, "PixelCopy.request: $e")
                code = PixelCopy.ERROR_UNKNOWN
                latch.countDown()
            }
        }
        if (!latch.await(3, TimeUnit.SECONDS)) code = PixelCopy.ERROR_TIMEOUT
        if (code != PixelCopy.SUCCESS) {
            bmp.recycle()
            return code to null
        }
        return code to bmp
    }

    override fun onVideoSize(w: Int, h: Int) = applyVideoAspect(w, h)

    override fun prompt(text: String?) {
        ui.post {
            banner.text = text ?: ""
            banner.visibility = if (text == null) View.GONE else View.VISIBLE
        }
    }

    override fun visibilityLog(): List<Pair<Long, Boolean>> = synchronized(visLog) { visLog.toList() }

    // ---- lifecycle ---------------------------------------------------------------

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        window.setBackgroundDrawable(ColorDrawable(Color.BLACK))
        val extDir = getExternalFilesDir(null) ?: filesDir
        cfg = SuiteConfig.load(extDir)
        rig = PlayerRig(this, cfg)
        runner = SuiteRunner(this, rig, cfg, File(extDir, "player-tests")) { ui.post { refreshAll() } }
        for (s in scenarios) {
            results[s.id] = Result(s.id, s.name)
            checked[s.id] = s.kind == Kind.AUTO
        }
        buildUi()
        autoFinish = intent.getBooleanExtra("finish", intent.hasExtra("run"))
    }

    override fun onStart() {
        super.onStart()
        synchronized(visLog) { visLog.add(SystemClock.elapsedRealtime() to true) }
    }

    override fun onStop() {
        synchronized(visLog) { visLog.add(SystemClock.elapsedRealtime() to false) }
        super.onStop()
    }

    private var autoRunDone = false

    override fun onResume() {
        super.onResume()
        // adb-started run: wait for the surfaces, then go.
        val spec = intent.getStringExtra("run")
        if (spec != null && !autoRunDone) {
            autoRunDone = true
            val wanted = if (spec == "all") scenarios.filter { it.kind == Kind.AUTO }
            else spec.split(',').map { it.trim() }.mapNotNull { Scenarios.byId(it) }
            if (wanted.isEmpty()) {
                Log.w(LOG_TAG, "run=$spec matched no scenario; ids: ${scenarios.joinToString(",") { it.id }}")
            } else {
                for (s in scenarios) checked[s.id] = wanted.contains(s)
                adapter.notifyDataSetChanged()
                ui.postDelayed({ startRun() }, 1_000)
            }
        }
    }

    override fun onDestroy() {
        runner.cancel()
        Thread { try { rig.release() } catch (e: Throwable) { /* shutting down */ } }.start()
        super.onDestroy()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (runner.running) {
            runner.cancel()
            return
        }
        @Suppress("DEPRECATION")
        super.onBackPressed()
    }

    // ---- run control -------------------------------------------------------------

    private fun startRun() {
        if (runner.running) return
        val list = scenarios.filter { checked[it.id] == true }
        if (list.isEmpty()) return
        runButton.text = "Stop"
        runner.start(list, results) {
            ui.post {
                runButton.text = "Run selected"
                refreshAll()
                if (autoFinish) finishAndRemoveTask()
            }
        }
    }

    private fun refreshAll() {
        adapter.notifyDataSetChanged()
        val pass = results.values.count { it.status == Status.PASS }
        val fail = results.values.count { it.status == Status.FAIL }
        val skip = results.values.count { it.status == Status.SKIP }
        val run = results.values.firstOrNull { it.status == Status.RUNNING }
        summary.text = buildString {
            append("pass $pass · fail $fail · skip $skip")
            if (run != null) append("   running: ${run.id}")
            runner.lastReportPath?.let { append("\nreport: $it") }
        }
        val idx = scenarios.indexOfFirst { results[it.id]?.status == Status.RUNNING }
        if (idx >= 0 && runner.running) listView.setSelection(idx)
    }

    // ---- UI ---------------------------------------------------------------------

    private fun buildUi() {
        val dm = resources.displayMetrics
        val landscape = dm.widthPixels >= dm.heightPixels
        val dp = dm.density
        fun px(v: Int) = (v * dp).toInt()

        val root = LinearLayout(this).apply { orientation = if (landscape) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL }

        // Video area: shaped video plane + overlay surface, same layering as MainActivity.
        videoArea = FrameLayout(this)
        videoFrame = FrameLayout(this)
        videoView = SurfaceView(this)
        videoView.holder.addCallback(VideoCallback())
        videoFrame.addView(videoView, FrameLayout.LayoutParams(-1, -1))
        videoArea.addView(videoFrame, FrameLayout.LayoutParams(-1, -1, Gravity.CENTER))
        overlayView = SurfaceView(this)
        overlayView.setZOrderMediaOverlay(true)
        overlayView.holder.setFormat(PixelFormat.TRANSLUCENT)
        overlayView.holder.addCallback(OverlayCallback())
        videoArea.addView(overlayView, FrameLayout.LayoutParams(-1, -1))
        banner = TextView(this).apply {
            setTextColor(Color.YELLOW)
            setBackgroundColor(Color.argb(200, 0, 0, 0))
            textSize = 18f
            setPadding(px(12), px(8), px(12), px(8))
            visibility = View.GONE
        }
        videoArea.addView(banner, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.CENTER_HORIZONTAL))

        val panel = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.rgb(18, 18, 24))
            setPadding(px(12), px(8), px(12), px(8))
        }
        panel.addView(TextView(this).apply {
            text = "Player tests"
            setTextColor(Color.WHITE)
            textSize = 22f
            typeface = Typeface.DEFAULT_BOLD
        })
        panel.addView(TextView(this).apply {
            text = "${Build.MANUFACTURER} ${Build.MODEL} · Android ${Build.VERSION.RELEASE} · config: ${cfg.source}"
            setTextColor(Color.LTGRAY)
            textSize = 11f
        })
        val buttons = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        runButton = Button(this).apply {
            text = "Run selected"
            setOnClickListener { if (runner.running) runner.cancel() else startRun() }
        }
        buttons.addView(runButton)
        buttons.addView(Button(this).apply {
            text = "All"
            setOnClickListener { for (s in scenarios) if (s.kind == Kind.AUTO) checked[s.id] = true; adapter.notifyDataSetChanged() }
        })
        buttons.addView(Button(this).apply {
            text = "None"
            setOnClickListener { for (s in scenarios) checked[s.id] = false; adapter.notifyDataSetChanged() }
        })
        panel.addView(buttons)

        listView = ListView(this).apply {
            divider = ColorDrawable(Color.rgb(40, 40, 50))
            dividerHeight = 1
            selector = ColorDrawable(Color.argb(110, 70, 120, 255))
            itemsCanFocus = false
            isFocusable = true
            isFocusableInTouchMode = true
        }
        adapter = RowAdapter()
        listView.adapter = adapter
        listView.setOnItemClickListener { _, _, pos, _ ->
            val s = scenarios[pos]
            checked[s.id] = checked[s.id] != true
            adapter.notifyDataSetChanged()
        }
        panel.addView(listView, LinearLayout.LayoutParams(-1, 0, 1f))
        summary = TextView(this).apply {
            setTextColor(Color.LTGRAY)
            textSize = 12f
            text = "idle"
        }
        panel.addView(summary)

        if (landscape) {
            root.addView(panel, LinearLayout.LayoutParams(0, -1, 1.05f))
            root.addView(videoArea, LinearLayout.LayoutParams(0, -1, 1f))
        } else {
            root.addView(videoArea, LinearLayout.LayoutParams(-1, 0, 0.8f))
            root.addView(panel, LinearLayout.LayoutParams(-1, 0, 1.4f))
        }
        setContentView(root)
        runButton.requestFocus()
    }

    private inner class RowAdapter : BaseAdapter() {
        override fun getCount() = scenarios.size
        override fun getItem(i: Int) = scenarios[i]
        override fun getItemId(i: Int) = i.toLong()
        override fun getView(i: Int, convert: View?, parent: ViewGroup?): View {
            val s = scenarios[i]
            val r = results[s.id]!!
            val row = (convert as? LinearLayout) ?: LinearLayout(this@TestSuiteActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(8, 8, 8, 8)
                addView(CheckBox(context).apply { isFocusable = false; isClickable = false; id = 1 })
                addView(LinearLayout(context).apply {
                    orientation = LinearLayout.VERTICAL
                    addView(TextView(context).apply { id = 2; setTextColor(Color.WHITE); textSize = 15f })
                    addView(TextView(context).apply { id = 3; textSize = 11f })
                }, LinearLayout.LayoutParams(0, -2, 1f))
                addView(TextView(context).apply { id = 4; textSize = 13f; typeface = Typeface.DEFAULT_BOLD; setPadding(12, 0, 4, 0) })
            }
            row.findViewById<CheckBox>(1).isChecked = checked[s.id] == true
            val tag = when (s.kind) { Kind.MANUAL -> "  [manual]"; Kind.DEBUG -> "  [debug]"; else -> "" }
            row.findViewById<TextView>(2).text = s.name + tag
            val detail = row.findViewById<TextView>(3)
            val status = row.findViewById<TextView>(4)
            val (label, color) = when (r.status) {
                Status.PENDING -> "" to Color.GRAY
                Status.RUNNING -> "RUNNING…" to Color.CYAN
                Status.PASS -> "PASS" to Color.rgb(90, 220, 110)
                Status.FAIL -> "FAIL" to Color.rgb(255, 90, 90)
                Status.SKIP -> "SKIP" to Color.rgb(240, 190, 60)
            }
            status.text = label
            status.setTextColor(color)
            detail.setTextColor(if (r.status == Status.FAIL) Color.rgb(255, 150, 150) else Color.GRAY)
            detail.text = when {
                r.reason != null -> r.reason
                r.status == Status.PASS -> "${r.durationMs / 1000.0} s"
                else -> ""
            }
            detail.visibility = if (detail.text.isNullOrEmpty()) View.GONE else View.VISIBLE
            return row
        }
    }

    // ---- surfaces (Home → back: hand both planes over, as PLAYER_INTEGRATION.md describes) ----

    private inner class VideoCallback : SurfaceHolder.Callback {
        override fun surfaceCreated(holder: SurfaceHolder) {}
        override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
            videoSurface = holder.surface
            if (videoDetached) {
                videoDetached = false
                rig.player?.setVideoSurface(holder.surface)
            }
        }
        override fun surfaceDestroyed(holder: SurfaceHolder) {
            videoSurface = null
            val p = rig.player
            if (p != null && p.isStarted) {
                p.setVideoSurface(null)
                videoDetached = true
            }
        }
    }

    private inner class OverlayCallback : SurfaceHolder.Callback {
        override fun surfaceCreated(holder: SurfaceHolder) {}
        override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
            overlaySurface = holder.surface
            overlayW = width
            overlayH = height
            val p = rig.player
            if (p != null && p.isStarted) {
                if (overlayDetached) {
                    overlayDetached = false
                    p.setOverlaySurface(holder.surface)
                }
                p.setSize(width, height)
            }
        }
        override fun surfaceDestroyed(holder: SurfaceHolder) {
            overlaySurface = null
            val p = rig.player
            if (p != null && p.isStarted) {
                p.setOverlaySurface(null)
                overlayDetached = true
            }
        }
    }

    /** MediaCodec stretches to its surface: shape the video plane to the content aspect, centred. */
    private fun applyVideoAspect(width: Int, height: Int) {
        if (width <= 0 || height <= 0) return
        ui.post {
            val pw = videoArea.width
            val ph = videoArea.height
            if (pw == 0 || ph == 0) return@post
            val va = width.toFloat() / height
            val pa = pw.toFloat() / ph
            val lp = videoFrame.layoutParams as FrameLayout.LayoutParams
            if (va > pa) {
                lp.width = pw
                lp.height = (pw / va).toInt()
            } else {
                lp.height = ph
                lp.width = (ph * va).toInt()
            }
            lp.gravity = Gravity.CENTER
            videoFrame.layoutParams = lp
            val l = (pw - lp.width) / 2f
            val t = (ph - lp.height) / 2f
            pic = RectF(l, t, l + lp.width, t + lp.height)
        }
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent?): Boolean {
        // Media/Play key runs, for remotes without a free OK on the Run button.
        if (keyCode == KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE && !runner.running) {
            startRun()
            return true
        }
        return super.onKeyDown(keyCode, event)
    }
}
