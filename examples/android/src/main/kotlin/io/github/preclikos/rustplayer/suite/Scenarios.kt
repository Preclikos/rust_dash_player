package io.github.preclikos.rustplayer.suite

import android.app.ActivityManager
import android.content.Context
import android.graphics.Color
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodecList
import android.os.Build
import android.os.Debug
import io.github.preclikos.rustplayer.LinkUnavailableException
import io.github.preclikos.rustplayer.RustPlayerProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import kotlin.math.abs
import kotlin.math.max

/** Cues of the test stream's forced WebVTT track (ms): start to end. */
private val FORCED_CUES = listOf(45880L to 47757L, 49300L to 51219L, 57517L to 58809L)

private fun mimeOfVideo(codecs: String): String? = when {
    Regex("^(hvc1|hev1)").containsMatchIn(codecs) -> "video/hevc"
    Regex("^(avc1|avc3)").containsMatchIn(codecs) -> "video/avc"
    codecs.startsWith("av01") -> "video/av01"
    Regex("^(dvh1|dvhe)").containsMatchIn(codecs) -> "video/dolby-vision"
    codecs.startsWith("vp09") -> "video/x-vnd.on2.vp9"
    else -> null
}

private fun mimeOfAudio(codecs: String): String? = when {
    codecs.startsWith("mp4a") -> "audio/mp4a-latm"
    codecs == "ec-3" -> "audio/eac3"
    codecs == "ac-3" -> "audio/ac3"
    codecs.contains("opus", true) -> "audio/opus"
    else -> null
}

private fun hasDecoder(mime: String, w: Int = 0, h: Int = 0): Boolean =
    MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { ci ->
        !ci.isEncoder && ci.supportedTypes.any { it.equals(mime, true) } &&
            (w == 0 || runCatching { ci.getCapabilitiesForType(mime).videoCapabilities?.isSizeSupported(w, h) == true }.getOrDefault(false))
    }

/** True when the device can send [encoding] as a bitstream (API 29+; null = unknown below). */
private fun directPlayback(encoding: Int, channelMask: Int): Boolean? {
    if (Build.VERSION.SDK_INT < 29) return null
    val fmt = AudioFormat.Builder().setEncoding(encoding).setSampleRate(48_000).setChannelMask(channelMask).build()
    val attr = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).setContentType(AudioAttributes.CONTENT_TYPE_MOVIE).build()
    return AudioTrack.isDirectPlaybackSupported(fmt, attr)
}

private fun hdrNames(mask: Int): String {
    val n = ArrayList<String>()
    if (mask and 1 != 0) n.add("DolbyVision")
    if (mask and 2 != 0) n.add("HDR10")
    if (mask and 4 != 0) n.add("HLG")
    if (mask and 8 != 0) n.add("HDR10+")
    return if (n.isEmpty()) "none" else n.joinToString("+")
}

private fun procThreads(): Int = runCatching {
    File("/proc/self/status").readLines().first { it.startsWith("Threads:") }.substringAfter(':').trim().toInt()
}.getOrDefault(-1)

private fun procFds(): Int = File("/proc/self/fd").list()?.size ?: -1

private fun memSample(ctx: Ctx): JSONObject {
    val mi = Debug.MemoryInfo()
    Debug.getMemoryInfo(mi)
    val am = ctx.host.activity.getSystemService(Context.ACTIVITY_SERVICE) as ActivityManager
    val info = ActivityManager.MemoryInfo()
    am.getMemoryInfo(info)
    return JSONObject()
        .put("pssMb", mi.totalPss / 1024)
        .put("nativeHeapMb", Debug.getNativeHeapAllocatedSize() / 1048576)
        .put("javaHeapMb", (Runtime.getRuntime().totalMemory() - Runtime.getRuntime().freeMemory()) / 1048576)
        .put("availMb", info.availMem / 1048576)
        .put("lowMemory", info.lowMemory)
        .put("threads", procThreads())
        .put("fds", procFds())
}

object Scenarios {
    val all: List<Scenario> = listOf(

        Scenario("startup", "Start: TTFF, low-start rung (≤720p), ABR climbs") {
            start()
            val first = waitEvent(30_000) { it.type == "track_changed" && it.str("kind") == "video" }
            val playing = waitType("playing", 20_000)
            metric("ttffMs", playing?.let { it.t - rig.startedAt })
            check(playing != null, "no \"playing\" within 20 s")
            val rep = first?.let { e -> videos().firstOrNull { it.optInt("id") == e.int("representation_id") } }
            val h = rep?.optInt("height")
            metric("startLabel", first?.str("label"))
            metric("startHeight", h)
            check(h != null && h in 1..720, "start rung ${first?.str("label") ?: "unknown"} is above 720p or unknown")
            sleep(14_000)
            val after = videoH()
            metric("heightAfter14s", after)
            metric("abrClimbed", if (h != null) after > h else null)
            metric("bandwidthMbps", rig.lastStats?.optLong("bandwidth_bps")?.let { it / 1_000_000.0 })
        },

        Scenario("timeline", "Edit lists: first position ≈ 0, clock tracks wall time") {
            start()
            val ready = waitType("ready", 20_000)
            val rp = ready?.json?.optLong("position_ms")
            metric("readyPositionMs", rp)
            check(rp != null && rp < 200, "first position $rp ms is not ≈ 0")
            check(waitType("playing", 20_000) != null, "no playing")
            sleep(1_000)
            val p0 = pos()
            val t0 = now()
            sleep(6_000)
            val ratio = (pos() - p0).toDouble() / (now() - t0)
            metric("clockRatio", "%.3f".format(ratio))
            check(abs(ratio - 1.0) < 0.05, "media clock ran at ${"%.3f".format(ratio)}x wall time")
            metric("avDriftMs", rig.lastStats?.opt("av_drift_ms")?.toString())
            metric("avDriftNote", "engine wall-vs-audio drift; lip-sync itself needs the conformance beep/flash asset")
        },

        Scenario("resume_pos", "Resume: startPositionMs 30000") {
            start(StartOpts(startPositionMs = 30_000))
            val ready = waitType("ready", 20_000)
            val rp = ready?.json?.optLong("position_ms")
            metric("readyPositionMs", rp)
            check(rp != null && abs(rp - 30_000) < 6_500, "did not start near 30 s (ready at $rp)")
            check(waitType("playing", 10_000) != null, "no playing")
            sleep(2_000)
            check(pos() >= 29_000, "position ${pos()} after resume is before the resume point")
        },

        Scenario("resume_frac", "Resume: startFraction 0.5") {
            start(StartOpts(startFraction = 0.5f))
            val ready = waitType("ready", 20_000)
            val dur = rig.tracks?.optLong("durationMs") ?: 0L
            val rp = ready?.json?.optLong("position_ms")
            metric("durationMs", dur)
            metric("readyPositionMs", rp)
            check(dur > 0 && rp != null && abs(rp - dur / 2) < 6_500, "did not start near 50 % (ready at $rp of $dur)")
        },

        Scenario("start_paused", "startPaused: ready without playing, paused seek, then play") {
            start(StartOpts(startPaused = true))
            check(waitType("ready", 20_000) != null, "no ready")
            check(waitType("playing", 2_500) == null, "played although startPaused")
            val p0 = pos()
            sleep(2_000)
            metric("pausedDriftMs", pos() - p0)
            check(abs(pos() - p0) < 100, "position moved while startPaused")
            check(ui { player().isPaused }, "isPaused is false")
            requireMainClip()
            val mark = rig.mark()
            ui { player().seekTo(20_000) }
            val ready = rig.waitType("ready", 10_000, mark)
            val rp = ready?.json?.optLong("position_ms")
            metric("pausedSeekReadyMs", rp)
            check(rp != null && abs(rp - 20_000) < 3_000, "paused seek did not report ready near 20 s ($rp)")
            sleep(1_500)
            check(rig.count("playing", null, mark) == 0, "paused seek started playback")
            check(ui { player().isPaused }, "not paused after the paused seek")
            metric("pausedSeekPositionMs", pos())
            ui { player().play() }
            check(rig.waitAdvance(pos(), 10_000) != null, "play after the paused seek did not advance")
        },

        Scenario("select_before_first_frame", "Track selection at tracks_ready: no rebuild storm") {
            start(StartOpts(audioLang = "en", onTracks = { p, t ->
                t.optJSONArray("audio").objs().firstOrNull()?.let { p.selectAudio(it.getInt("adapt"), it.getInt("repr")) }
                t.optJSONArray("text").objs().firstOrNull()?.let { p.selectSubtitle(it.getInt("adapt"), it.getInt("repr")) }
            }))
            val playing = waitType("playing", 20_000)
            sleep(6_000)
            val rebuilds = rig.count("buffering", "track_switch")
            val stalls = rig.count("buffering", "stall")
            metric("ttffMs", playing?.let { it.t - rig.startedAt })
            metric("trackSwitchRebuilds", rebuilds)
            metric("stalls", stalls)
            check(playing != null, "no playing")
            check(rebuilds <= 1 && stalls <= 1, "rebuild/stall storm: $rebuilds track_switch, $stalls stall")
        },

        Scenario("seek", "Seek: inside buffer, forward outside, back outside") {
            startAndPlay()
            requireMainClip()
            sleep(8_000)
            seekLatency("seekInBuffer", pos() + 8_000)
            seekLatency("seekForward", 45_000)
            sleep(3_000)
            seekLatency("seekBack", 5_000)
            metric("dropped", dbg().optJSONObject("video")?.optLong("frames_dropped"))
            metric("stalls", stalls())
        },

        Scenario("pause_soak", "Pause/resume ×40 without drift or stalls") {
            startAndPlay()
            requireMainClip()
            sleep(3_000)
            val mark = rig.mark()
            var p0 = pos()
            var playMs = 0L
            var badHold = 0
            var badFlag = 0
            repeat(40) {
                ui { player().pause() }
                sleep(250)
                if (!ui { player().isPaused }) badFlag++
                val held = pos()
                sleep(250)
                if (abs(pos() - held) > 50) badHold++
                val t = now()
                ui { player().play() }
                sleep(600)
                playMs += now() - t
                if (pos() > 56_000) {
                    ui { player().seekTo(3_000) }
                    sleep(1_500)
                    p0 = pos()
                    playMs = 0
                }
            }
            val advanced = pos() - p0
            val paused = rig.count("paused", null, mark)
            val playing = rig.count("playing", null, mark)
            metric("pauseHoldViolations", badHold)
            metric("isPausedMismatches", badFlag)
            metric("advancedMs", advanced)
            metric("wallPlayMs", playMs)
            metric("pausedEvents", paused)
            metric("playingEvents", playing)
            metric("stalls", stalls())
            check(badHold == 0, "position moved while paused ($badHold times)")
            check(badFlag == 0, "isPaused false right after pause() ($badFlag times)")
            check(advanced > playMs * 0.5, "playback barely advanced across cycles ($advanced ms in $playMs ms)")
            check(paused >= 36 && playing >= 36, "state events missing: $paused paused / $playing playing of 40")
        },

        Scenario("abr_manual", "Quality: 1080p → 480p → Auto (switch latency, no stall)") {
            startAndPlay()
            val r1080 = findVideo { it.optInt("height") == 1080 && isSdr(it) }
            val r480 = findVideo { it.optInt("height") == 480 && isSdr(it) }
            if (r1080 == null || r480 == null) skip("no SDR 1080p/480p rungs offered here")
            val mark = rig.mark()
            switchVideo("to1080", r1080)
            sleep(3_000)
            switchVideo("to480", r480)
            sleep(3_000)
            ui { player().selectVideoAuto() }
            sleep(12_000)
            metric("heightAfterAuto", videoH())
            metric("stalls", stalls(mark))
            check(stalls(mark) == 0, "${stalls(mark)} stall(s) during manual switches")
        },

        Scenario("abr_soft", "Soft (ABR-style) switch 480p ↔ 1080p: seamless, no buffering event") {
            startAndPlay()
            val hi = findVideo { it.optInt("height") == 1080 && isSdr(it) }
            val lo = findVideo { it.optInt("height") == 480 && isSdr(it) }
            if (hi == null || lo == null) skip("no SDR 1080p/480p rungs offered here")
            sleep(4_000)
            switchVideo("softTo480", lo, soft = true)
            sleep(3_000)
            switchVideo("softTo1080", hi, soft = true)
            sleep(3_000)
            metric("dropped", dbg().optJSONObject("video")?.optLong("frames_dropped"))
        },

        Scenario("hdr_sdr", "HDR10 4K ↔ SDR 1080p both directions") {
            val hi4k = { v: JSONObject -> v.optInt("height") >= 2160 && !v.optBoolean("dolbyVision") }
            start(StartOpts(onTracks = { p, t ->
                t.optJSONArray("video").objs().firstOrNull(hi4k)?.let { p.selectVideo(it.getInt("adapt"), it.getInt("repr")) }
            }))
            waitType("tracks_ready", 20_000)
            metric("displayHdr", hdrNames(host.displayHdrTypes()))
            val hi = findVideo(hi4k)
            val sdr = findVideo { it.optInt("height") == 1080 && isSdr(it) && Regex("^(hvc1|hev1)\\.1").containsMatchIn(it.optString("codecs")) }
            if (hi == null) skip("no 4K HDR rung offered here (pruned by the decoder capability check)")
            if (sdr == null) skip("no SDR 1080p HEVC rung offered here")
            check(waitType("playing", 25_000) != null, "no playing on the 4K rung")
            metric("startHeight", videoH())
            sleep(5_000)
            switchVideo("hdrToSdr", sdr)
            sleep(5_000)
            switchVideo("sdrToHdr", hi)
            sleep(5_000)
            metric("videoOutput", dbg().optJSONObject("video")?.optString("output"))
            metric("dropped", dbg().optJSONObject("video")?.optLong("frames_dropped"))
        },

        Scenario("dv_p8", "Dolby Vision p8 plays (platform DV decoder or HDR10 base layer)") {
            val isDv = { v: JSONObject -> v.optBoolean("dolbyVision") }
            start(StartOpts(onTracks = { p, t ->
                t.optJSONArray("video").objs().firstOrNull(isDv)?.let { p.selectVideo(it.getInt("adapt"), it.getInt("repr")) }
            }))
            waitType("tracks_ready", 20_000)
            metric("displayHdr", hdrNames(host.displayHdrTypes()))
            metric("dvDecoder", hasDecoder("video/dolby-vision"))
            val dv = findVideo(isDv) ?: skip("no Dolby Vision rep offered here (pruned)")
            metric("dvCodecs", dv.optString("codecs"))
            check(waitType("playing", 25_000) != null, "no playing")
            sleep(6_000)
            val d = dbg().optJSONObject("video")
            metric("rep", "${d?.optInt("representation")} ${d?.optInt("width")}x${d?.optInt("height")}")
            metric("decoder", d?.optString("decoder"))
            metric("dropped", d?.optLong("frames_dropped"))
            check((d?.optInt("width") ?: 0) >= 1920, "picture width ${d?.optInt("width")}")
        },

        Scenario("audio_eac3", "E-AC-3 audio (bitstream passthrough when the device can)") {
            val isEc3 = { a: JSONObject -> a.optString("codecs") == "ec-3" }
            start(StartOpts(passthrough = true, onTracks = { p, t ->
                t.optJSONArray("audio").objs().firstOrNull(isEc3)?.let { p.selectAudio(it.getInt("adapt"), it.getInt("repr")) }
            }))
            waitType("tracks_ready", 20_000)
            val ec3 = audios().firstOrNull(isEc3) ?: skip("no E-AC-3 track offered here")
            val direct = directPlayback(AudioFormat.ENCODING_E_AC3, AudioFormat.CHANNEL_OUT_5POINT1)
            metric("deviceDirectEac3", direct)
            check(waitType("playing", 20_000) != null, "no playing")
            sleep(4_000)
            val a = dbg().optJSONObject("audio")
            val codec = a?.optString("codec") ?: ""
            metric("audioLabel", ec3.optString("label"))
            metric("audioCodec", codec)
            metric("passthrough", a?.optBoolean("passthrough"))
            metric("audioOutput", a?.optString("output"))
            check(Regex("ec-?3|eac3|e-ac", RegexOption.IGNORE_CASE).containsMatchIn(codec), "audio codec in use is '$codec', not E-AC-3")
            if (direct == true) check(a?.optBoolean("passthrough") == true, "device supports E-AC-3 direct playback but the player decoded to PCM")
            check(rig.waitAdvance(pos(), 8_000) != null, "playback not advancing")
            check(rig.count("buffering", "stall") <= 1, "stalled while on E-AC-3")
        },

        Scenario("audio_switch", "Audio switch across every playable track, then seek") {
            val url = cfg.streams["audio3"]
            startAndPlay(StartOpts(url = url))
            metric("stream", if (url != null) "audio3 (config)" else "main")
            val tracks = audios()
            metric("audioTracks", tracks.size)
            if (tracks.size < 2) skip("only one audio track offered (set streams.audio3 in test-config.json for a multi-audio asset)")
            for (i in tracks.indices) {
                val a = tracks[(i + 1) % tracks.size]
                val mark = rig.mark()
                val t0 = now()
                selectAudio(a)
                val ch = rig.waitEvent(15_000, mark) { it.type == "track_changed" && it.str("kind") == "audio" && it.int("representation_id") == a.optInt("id") }
                val adv = rig.waitAdvance(pos() - 1000, 15_000)
                metric("switch${i}Ms", if (ch != null && adv != null) now() - t0 else null)
                metric("switch${i}PeakDb", rig.lastStats?.opt("audio_peak_db")?.toString())
                check(ch != null && adv != null, "switch to ${a.optString("label")} failed")
            }
            if ((rig.tracks?.optLong("durationMs") ?: 0) > 40_000) seekLatency("seekAfterAudio", 30_000)
            check(rig.errors(since).isEmpty(), "error event during audio switches")
        },

        Scenario("aac96", "96 kHz AAC (the test stream) plays with sound") {
            start(StartOpts(passthrough = false))
            val first = waitEvent(20_000) { it.type == "track_changed" && it.str("kind") == "audio" }
            metric("firstAudio", first?.str("label"))
            sleep(15_000)
            val audio = rig.eventsSince().filter { it.type == "track_changed" && it.str("kind") == "audio" }.map { it.str("label") }
            metric("audioTracks", JSONArray(audio))
            metric("positionMs", pos())
            check(rig.waitAdvance(pos(), 8_000) != null, "not playing after 15 s")
            check(first != null && Regex("AAC", RegexOption.IGNORE_CASE).containsMatchIn(first.str("label")) && audio.size == 1,
                "expected the AAC track throughout, got $audio")
            // Peak levels from the 1 Hz stats: sound actually reached the mixer.
            val peaks = rig.eventsSince().filter { it.type == "stats" }.mapNotNull { e ->
                e.json.optJSONArray("audio_peak_db")?.let { max(it.optDouble(0, -200.0), it.optDouble(1, -200.0)) }
            }
            val maxPeak = peaks.maxOrNull()
            metric("maxPeakDb", maxPeak)
            if (maxPeak != null) check(maxPeak > -70.0, "audio peak never above -70 dB: silent output")
            else metric("peakNote", "no peak data in stats on this path")
            metric("audioUnderruns", dbg().optJSONObject("audio")?.optLong("underruns"))
        },

        Scenario("start_gap", "Start gap: audio starting 1 s late still plays (gap jump)") {
            val url = cfg.streams["late"] ?: skip("no streams.late in test-config.json (manifest whose audio starts 1 s late)")
            start(StartOpts(url = url))
            val playing = waitType("playing", 20_000)
            val adv = if (playing != null) rig.waitAdvance(pos(), 10_000) else null
            metric("ttffMs", playing?.let { it.t - rig.startedAt })
            val d = dbg()
            metric("videoBufferMs", d.optJSONObject("video")?.optJSONObject("pipeline")?.optLong("buffer_ahead_ms"))
            metric("audioBufferMs", d.optJSONObject("audio")?.optJSONObject("pipeline")?.optLong("buffer_ahead_ms"))
            check(adv != null, "stuck at ${pos()} ms")
            val seq = rig.eventsSince().filter { it.type in setOf("ready", "playing", "paused", "buffering") }
                .map { it.type + (if (it.str("reason").isNotEmpty()) ":" + it.str("reason") else "") }
            metric("stateEvents", JSONArray(seq))
            val readyCount = seq.count { it == "ready" }
            check(readyCount == 1, "ready reported $readyCount times")
            check(seq.isNotEmpty() && seq.last() == "playing", "last state reported is ${seq.lastOrNull()}, not playing")
        },

        Scenario("subs_vtt", "Subtitles: forced WebVTT on/off + ExoPlayer placement") {
            start(StartOpts(startPositionMs = 44_000))
            waitType("playing", 20_000)
            requireMainClip()
            val t = texts().firstOrNull() ?: skip("no text track")
            requireOverlayCapture()
            selectText(t)
            untilPos(49_800, 20_000) // cue 2: 49.300 → 51.219
            val k = ink()
            metric("ink", k.toJson())
            check(k.count > 0, "cue not drawn (PixelCopy code ${k.code}; an empty copy can also mean the compositor hides the overlay from capture)")
            if (k.bbox != null) {
                // Default anchor is the whole surface (the cue may sit in the
                // letterbox bar): 8 % bottom padding of the surface height.
                val sz = host.overlaySize()
                val bottom = k.bbox[3] / sz[1].toFloat()
                metric("textBottomFrac", "%.3f".format(bottom))
                check(bottom > 0.85 && bottom < 0.98, "cue bottom at ${"%.3f".format(bottom)} of the surface height")
            }
            ui { player().clearSubtitles() }
            sleep(600)
            check(ink().count == 0, "cue still drawn after subtitles off")
        },

        Scenario("subs_latency", "Subtitle display latency vs cue start / end (forced VTT)") {
            start(StartOpts(startPositionMs = 43_000))
            waitType("playing", 20_000)
            requireMainClip()
            val t = texts().firstOrNull() ?: skip("no text track")
            requireOverlayCapture()
            selectText(t)
            val res = JSONArray()
            var worst = 0L
            var missing = false
            for ((s, e) in FORCED_CUES) {
                val on = inkEdge(s - 600, true, 4_000)
                val off = inkEdge(e - 600, false, 4_000)
                val showL = on?.let { it.first - s }
                val hideL = off?.let { it.first - e }
                res.put(JSONObject().put("cueStartMs", s).put("shownAtMs", on?.first).put("showLatencyMs", showL)
                    .put("cueEndMs", e).put("hiddenAtMs", off?.first).put("hideLatencyMs", hideL))
                for (v in listOf(showL, hideL)) {
                    if (v == null) missing = true else worst = max(worst, abs(v))
                }
            }
            metric("cues", res)
            metric("worstAbsLatencyMs", if (missing) null else worst)
            // One frame at 24 fps is 42 ms; the PixelCopy polling adds up to ~100 ms of its own.
            check(!missing, "a cue edge was not seen within 4 s")
            check(worst <= 300, "subtitle edge off by $worst ms (includes about 100 ms capture-poll slack)")
        },

        Scenario("subs_style", "Subtitle style: yellow, 1.3×") {
            start(StartOpts(startPositionMs = 44_000))
            waitType("playing", 20_000)
            requireMainClip()
            val t = texts().firstOrNull() ?: skip("no text track")
            requireOverlayCapture()
            selectText(t)
            untilPos(49_600, 20_000)
            val a = ink()
            ui { player().setSubtitleStyle(Color.YELLOW, Color.BLACK, 1.3f) }
            sleep(500)
            val b = ink()
            metric("before", a.toJson())
            metric("after", b.toJson())
            val rgb = b.rgb
            check(rgb != null && rgb[2] < rgb[0] - 60, "text not yellow (rgb ${rgb?.toList()})")
            val ab = a.bbox
            val bb = b.bbox
            check(ab != null && bb != null && (bb[3] - bb[1]) > (ab[3] - ab[1]), "text not larger")
            ui { player().setSubtitleStyle(Color.WHITE, Color.BLACK, 1.0f) }
        },

        Scenario("subs_sidecar", "Sidecar subtitle file (external track)") {
            skip("RustPlayer (Kotlin) has no external/sidecar subtitle API; the core's add_external_subtitle_track is not exposed over JNI")
        },

        Scenario("ass", "ASS typesetting over 1080p (render cost, dropped frames)") {
            if (cfg.ass.isEmpty()) skip("no \"ass\" manifests in test-config.json (loose .ass files need the sidecar API, which Android lacks)")
            requireOverlayCapture()
            for ((i, a) in cfg.ass.withIndex()) {
                val (label, url) = a
                val want1080 = { v: JSONObject -> v.optInt("height") == 1080 && isSdr(v) }
                start(StartOpts(url = url, onTracks = { p, t ->
                    t.optJSONArray("video").objs().firstOrNull(want1080)?.let { p.selectVideo(it.getInt("adapt"), it.getInt("repr")) }
                    t.optJSONArray("text").objs().firstOrNull()?.let { p.selectSubtitle(it.getInt("adapt"), it.getInt("repr")) }
                }))
                waitType("tracks_ready", 20_000)
                if (texts().isEmpty()) {
                    check(false, "$label: manifest has no text track")
                    continue
                }
                waitType("playing", 25_000)
                val d0 = dbg().optJSONObject("video")
                var samples = 0
                var inked = 0
                val tEnd = now() + 30_000
                while (now() < tEnd && rig.player != null) {
                    sleep(1_000)
                    samples++
                    if (ink().count > 0) inked++
                }
                val d1 = dbg().optJSONObject("video")
                metric("ass${i}Label", label)
                metric("ass${i}DroppedFrames", (d1?.optLong("frames_dropped") ?: 0) - (d0?.optLong("frames_dropped") ?: 0))
                metric("ass${i}DecodedFrames", (d1?.optLong("frames_decoded") ?: 0) - (d0?.optLong("frames_decoded") ?: 0))
                metric("ass${i}RenderGapMaxMs", d1?.optLong("render_gap_max_ms"))
                metric("ass${i}SecondsWithInk", "$inked/$samples")
                check(inked > 0, "$label: nothing drawn")
            }
        },

        Scenario("end", "End of stream (\"ended\" counts as pass)") {
            start(StartOpts(startPositionMs = 50_000))
            val end = waitType("end_of_stream", 30_000)
            metric("endPositionMs", pos())
            check(end != null, "no end_of_stream within 30 s")
        },

        Scenario("link_unavailable", "Typed error: link_unavailable from the provider hook", expectsError = true) {
            var n = 0
            val prov = start(StartOpts(outageSecs = 5))
            prov.hook = { _, type ->
                if (type == RustPlayerProvider.RequestType.SEGMENT && ++n > 3) throw LinkUnavailableException("test: link service down")
                null
            }
            val err = waitType("error", 60_000)
            metric("error", err?.json?.toString())
            check(err != null && err.str("kind") == "link_unavailable", "expected link_unavailable, got ${err?.str("kind")}")
        },

        Scenario("http_404", "Typed error: HTTP 404 on a segment", expectsError = true) {
            var n = 0
            val prov = start(StartOpts(outageSecs = 5))
            val base = rig.manifestUrl.substringBeforeLast('/') + "/"
            prov.hook = { _, type ->
                if (type == RustPlayerProvider.RequestType.SEGMENT && ++n > 3) RustPlayerProvider.PreparedRequest(base + "no-such-segment.mp4") else null
            }
            val err = waitType("error", 60_000)
            metric("error", err?.json?.toString())
            check(err != null && err.str("kind").startsWith("http_4"), "expected http_4xx, got ${err?.str("kind")}")
        },

        Scenario("outage", "Network outage 6 s, then recovery (no fatal error)") {
            var down = false
            val prov = start(StartOpts(bufferMaxSecs = 8))
            prov.hook = { _, type ->
                if (down && type == RustPlayerProvider.RequestType.SEGMENT) RustPlayerProvider.PreparedRequest("http://127.0.0.1:9/outage") else null
            }
            val playing = waitType("playing", 20_000)
            metric("ttffMs", playing?.let { it.t - rig.startedAt })
            check(playing != null, "no playing")
            sleep(4_000)
            val mark = rig.mark()
            down = true
            sleep(6_000)
            down = false
            val err = rig.waitType("error", 12_000, mark)
            metric("retries", dbg().optJSONObject("session")?.optLong("pipeline_retries"))
            metric("stalls", stalls(mark))
            check(err == null, "fatal error: ${err?.str("kind")} ${err?.str("detail")}")
            check(rig.waitAdvance(pos(), 10_000) != null, "playback did not continue")
        },

        Scenario("pruning", "Capability pruning: every offered rep has a decoder here") {
            start()
            waitType("tracks_ready", 20_000)
            val bad = ArrayList<String>()
            val vOut = JSONArray()
            val aOut = JSONArray()
            for (v in videos()) {
                val c = v.optString("codecs")
                val h = v.optInt("height")
                val w = v.optInt("width")
                vOut.put("$c ${w}x$h")
                val mime = mimeOfVideo(c)
                if (mime == null) {
                    bad.add("video $c (unknown mime)")
                    continue
                }
                var ok = hasDecoder(mime, w, h)
                // Dolby Vision p8 may legitimately play as its HEVC base layer.
                if (!ok && mime == "video/dolby-vision") ok = hasDecoder("video/hevc", w, h)
                if (!ok) bad.add("video $c ${w}x$h has no decoder")
            }
            for (a in audios()) {
                val c = a.optString("codecs")
                aOut.put("$c #${a.optInt("id")}")
                val mime = mimeOfAudio(c)
                var ok = mime != null && hasDecoder(mime)
                if (!ok && c == "ec-3") ok = directPlayback(AudioFormat.ENCODING_E_AC3, AudioFormat.CHANNEL_OUT_5POINT1) == true
                if (!ok && c == "ac-3") ok = directPlayback(AudioFormat.ENCODING_AC3, AudioFormat.CHANNEL_OUT_5POINT1) == true
                if (!ok) bad.add("audio $c has no decoder or passthrough")
            }
            metric("video", vOut)
            metric("audio", aOut)
            metric("hasDolbyVisionDecoder", hasDecoder("video/dolby-vision"))
            metric("hasAv1Decoder", hasDecoder("video/av01"))
            check(videos().isNotEmpty() && audios().isNotEmpty(), "no video or no audio track offered at all")
            check(bad.isEmpty(), "offered but undecodable: ${bad.joinToString("; ")}")
        },

        Scenario("wrapped", "Wrapped licence v2 (needs test-config.json)") {
            if (!cfg.hasLicence) skip("no licence in test-config.json")
            val prov = start(StartOpts(wrappedLicence = true))
            val playing = waitType("playing", 25_000)
            metric("ttffMs", playing?.let { it.t - rig.startedAt })
            check(playing != null, "no playing with the wrapped licence")
            metric("licenceRequests", prov.licenceRequests.get())
            metric("hostKeyRequests", prov.keyRequests.get())
            check(prov.keyRequests.get() == 0, "the host resolveKey was consulted: wrapped licence not used")
            check(prov.licenceRequests.get() > 0, "no LICENSE request went through the provider")
        },

        Scenario("caps", "Device: decoder (HW/SW), output path, HDR display, refresh, passthrough") {
            @Suppress("DEPRECATION")
            val disp = host.activity.windowManager.defaultDisplay
            val hz0 = disp.refreshRate
            startAndPlay()
            sleep(8_000)
            val d = dbg()
            val v = d.optJSONObject("video")
            val a = d.optJSONObject("audio")
            val dec = v?.optString("decoder") ?: ""
            metric("decoder", dec)
            metric("videoOutput", v?.optString("output"))
            metric("videoCodec", v?.optString("codec"))
            metric("audioOutput", a?.optString("output"))
            metric("audioPassthrough", a?.optBoolean("passthrough"))
            metric("displayHdr", hdrNames(host.displayHdrTypes()))
            metric("refreshHzBefore", hz0)
            metric("refreshHzDuring", disp.refreshRate)
            metric("afrNote", "refresh rate is recorded only; the library applies AFR itself on the direct plane")
            metric("modes", JSONArray(disp.supportedModes.map { "${it.physicalWidth}x${it.physicalHeight}@${"%.2f".format(it.refreshRate)}" }))
            metric("directEac3", directPlayback(AudioFormat.ENCODING_E_AC3, AudioFormat.CHANNEL_OUT_5POINT1))
            metric("directAc3", directPlayback(AudioFormat.ENCODING_AC3, AudioFormat.CHANNEL_OUT_5POINT1))
            metric("hevcDecoder4k", hasDecoder("video/hevc", 3840, 2160))
            val soft = dec.startsWith("c2.android.") || dec.startsWith("OMX.google.")
            check(dec.isNotEmpty(), "decoder name not reported")
            check(!soft, "software decoder in use: $dec")
            check((v?.optLong("frames_decoded") ?: 0) > 0, "no frames decoded")
        },

        Scenario("long_play", "Whole clip with memory samples", timeoutMs = 240_000) {
            startAndPlay()
            val mem = JSONArray()
            var end: Ev? = null
            val t0 = now()
            var low = false
            while (end == null && now() - t0 < 100_000) {
                val m = memSample(this)
                mem.put(m)
                if (m.optBoolean("lowMemory")) low = true
                end = waitType("end_of_stream", 5_000)
            }
            metric("memory", mem)
            metric("dropped", dbg().optJSONObject("video")?.optLong("frames_dropped"))
            metric("stalls", stalls())
            check(end != null, "did not reach the end")
            check(!low, "the system reported low memory during playback")
            val first = mem.optJSONObject(0)?.optLong("pssMb") ?: 0
            val last = mem.optJSONObject(mem.length() - 1)?.optLong("pssMb") ?: 0
            metric("pssGrowthMb", last - first)
            check(last - first < 150, "PSS grew by ${last - first} MB over one clip")
        },

        Scenario("lifecycle", "Debug: create / play / release ×20 — memory, thread and fd census", kind = Kind.DEBUG, timeoutMs = 900_000) {
            val rows = JSONArray()
            var allPlayed = true
            for (i in 1..20) {
                start()
                val playing = waitType("playing", 20_000)
                if (playing == null) allPlayed = false
                if (i % 2 == 0) texts().firstOrNull()?.let { selectText(it) }
                sleep(3_000)
                rig.release()
                sleep(1_500)
                val m = memSample(this).put("cycle", i).put("playing", playing != null)
                rows.put(m)
                android.util.Log.i(LOG_TAG, "lifecycle $m")
            }
            metric("cycles", rows)
            val second = rows.getJSONObject(1)
            val last = rows.getJSONObject(19)
            val dPss = last.optLong("pssMb") - second.optLong("pssMb")
            val dThreads = last.optInt("threads") - second.optInt("threads")
            val dFds = last.optInt("fds") - second.optInt("fds")
            metric("pssGrowthMb", dPss)
            metric("threadGrowth", dThreads)
            metric("fdGrowth", dFds)
            check(allPlayed, "some cycle did not reach playing")
            check(dThreads <= 4, "threads grew by $dThreads over 18 cycles")
            check(dFds <= 8, "file descriptors grew by $dFds over 18 cycles")
            check(dPss < 40, "PSS grew by $dPss MB over 18 cycles")
        },

        Scenario("visibility", "Home → back (manual: press Home during playback, return)", kind = Kind.MANUAL, timeoutMs = 240_000) {
            startAndPlay()
            val vis0 = host.visibilityLog().size
            host.prompt("Press HOME now, come back to this app after ~15 s")
            val t0 = now()
            while (now() - t0 < 120_000 && host.visibilityLog().size < vis0 + 2) sleep(500)
            host.prompt(null)
            val seen = host.visibilityLog().drop(vis0)
            metric("visibility", JSONArray(seen.map { (t, v) -> "${t - t0}:${if (v) "shown" else "hidden"}" }))
            check(seen.size >= 2, "no hide/show seen within 120 s")
            if (seen.size >= 2) {
                sleep(2_500)
                val before = pos()
                check(rig.waitAdvance(before, 12_000) != null, "did not resume after return")
                check(ui { !player().isPaused }, "still paused after return")
                metric("positionAfterReturnMs", pos())
                check(rig.errors(since).isEmpty(), "error event around Home → back")
            }
        },
    )

    fun byId(id: String): Scenario? = all.firstOrNull { it.id == id }
}
