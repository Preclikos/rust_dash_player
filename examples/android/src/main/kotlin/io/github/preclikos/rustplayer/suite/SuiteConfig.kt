package io.github.preclikos.rustplayer.suite

import android.util.Log
import io.github.preclikos.rustplayer.RustPlayerProvider
import org.json.JSONObject
import java.io.File
import java.util.concurrent.atomic.AtomicInteger

const val LOG_TAG = "PlayerTests"

/** Public encrypted test stream (60 s clip: SDR/HDR/DV ladder, AAC + E-AC-3, forced WebVTT). */
const val MAIN_STREAM_URL = "https://preclikos.cz/examples/encrypted/manifest.mpd"

/**
 * Optional `test-config.json` in the app's external files dir
 * (`adb push test-config.json /sdcard/Android/data/<package>/files/`).
 * See `test-config.example.json` next to the demo app's sources.
 */
class SuiteConfig(
    val mainUrl: String,
    val licenceUrl: String?,
    val licenceSecret: String?,
    val licenceSecretId: String?,
    /** Named extra streams: `audio3` (several audio tracks), `late` (audio starts late). */
    val streams: Map<String, String>,
    /** DASH manifests carrying ASS subtitle tracks: label -> url. */
    val ass: List<Pair<String, String>>,
    /** Extra ClearKey pairs (KID hex -> key hex) for the configured streams. */
    val extraKeys: Map<String, String>,
    val source: String,
) {
    val hasLicence: Boolean get() = !licenceUrl.isNullOrBlank() && !licenceSecret.isNullOrBlank()

    companion object {
        fun load(dir: File?): SuiteConfig {
            val f = dir?.let { File(it, "test-config.json") }
            if (f == null || !f.isFile) return SuiteConfig(MAIN_STREAM_URL, null, null, null, emptyMap(), emptyList(), emptyMap(), "defaults (no test-config.json)")
            return try {
                val o = JSONObject(f.readText())
                val lic = o.optJSONObject("licence")
                val streams = HashMap<String, String>()
                o.optJSONObject("streams")?.let { s -> s.keys().forEach { k -> s.optString(k).takeIf { it.isNotBlank() }?.let { v -> streams[k] = v } } }
                val ass = ArrayList<Pair<String, String>>()
                o.optJSONArray("ass")?.let { a ->
                    for (i in 0 until a.length()) {
                        val e = a.optJSONObject(i) ?: continue
                        val u = e.optString("url")
                        if (u.isNotBlank()) ass.add(e.optString("label", u) to u)
                    }
                }
                val keys = HashMap<String, String>()
                o.optJSONObject("clearKeys")?.let { s -> s.keys().forEach { k -> keys[k.lowercase()] = s.optString(k).lowercase() } }
                SuiteConfig(
                    mainUrl = streams.remove("main") ?: MAIN_STREAM_URL,
                    licenceUrl = lic?.optString("url")?.takeIf { it.isNotBlank() && !it.contains('<') },
                    licenceSecret = lic?.optString("secret")?.takeIf { it.isNotBlank() && !it.contains('<') },
                    licenceSecretId = lic?.optString("secretId")?.takeIf { it.isNotBlank() },
                    streams = streams, ass = ass, extraKeys = keys, source = f.absolutePath,
                )
            } catch (e: Exception) {
                Log.w(LOG_TAG, "test-config.json unreadable: $e")
                SuiteConfig(MAIN_STREAM_URL, null, null, null, emptyMap(), emptyList(), emptyMap(), "defaults (test-config.json unreadable: ${e.message})")
            }
        }
    }
}

/**
 * The generic request/key hooks, made scriptable: [hook] sees every request
 * (and may rewrite it or throw LinkUnavailableException), [useKeys] false
 * leaves key delivery to a wrapped licence.
 */
class SuiteProvider(extraKeys: Map<String, String>, private val useKeys: Boolean = true) : RustPlayerProvider {
    @Volatile var hook: ((url: String, type: RustPlayerProvider.RequestType) -> RustPlayerProvider.PreparedRequest?)? = null
    val keyRequests = AtomicInteger()
    val licenceRequests = AtomicInteger()

    private val keys: Map<String, ByteArray> = HashMap<String, ByteArray>().apply {
        // The public test streams' ClearKeys (examples/..., conformance asset).
        put("0fd37dac41c0e987e68d43b801b1210c", hex("fd8d9f408c2bd702970afcd3b219e791"))
        put("519af81ab2d284f52aa8257d96b5e4bd", hex("627ef72b42d98770dec20ecab46cd1f4"))
        put("5fe47a2b5a43523cb79bb96e0a15d106", hex("9355c4ddaedb22347380f4835b1f77e5"))
        put("643819c17e42b72a9fa50b617fa7db2b", hex("635f62d75077894b3c193e5f8de0c9c1"))
        put("00112233445566778899aabbccddeeff", hex("0123456789abcdef0123456789abcdef"))
        extraKeys.forEach { (k, v) -> if (k.length == 32 && v.length == 32) put(k, hex(v)) }
    }

    override fun onRequest(url: String, type: RustPlayerProvider.RequestType): RustPlayerProvider.PreparedRequest {
        if (type == RustPlayerProvider.RequestType.LICENSE) licenceRequests.incrementAndGet()
        return hook?.invoke(url, type) ?: RustPlayerProvider.PreparedRequest(url)
    }

    override fun resolveKey(kid: ByteArray): ByteArray? {
        keyRequests.incrementAndGet()
        return if (useKeys) keys[kid.joinToString("") { "%02x".format(it) }] else null
    }

    private fun hex(s: String): ByteArray =
        ByteArray(s.length / 2) { ((s[it * 2].digitToInt(16) shl 4) or s[it * 2 + 1].digitToInt(16)).toByte() }
}
