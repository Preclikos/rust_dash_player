// RustPlayerTizen test app: stream picker, transport, track/style menu,
// debug HUD and an automated scenario run that POSTs a JSON report
// (schema in README.md). Loaded by the Tizen shell (manifest.json) or by
// test.html on a desktop. ES2017 at most (Chromium 56-63): async/await yes,
// ?. / ?? / object spread no.
(function (g) {
  'use strict';
  var BASE = g.RP_BASE || '';
  // ?shellhook=1 (desktop only): install a fetch wrapper like the Tizen
  // shell's gate hook, to check that requests survive being re-wrapped.
  if (/[?&]shellhook=1/.test(location.search) && g.fetch) {
    var origFetch = g.fetch;
    g.fetch = function (input, init) {
      if (input && input.url) { return origFetch.call(this, new Request(input.url, input), init); }
      return origFetch.apply(this, arguments);
    };
  }
  var REPORT_SCHEMA = 1;
  var q = {};
  (location.search || '').replace(/^\?/, '').split('&').forEach(function (kv) {
    if (!kv) { return; }
    var i = kv.indexOf('=');
    q[decodeURIComponent(i < 0 ? kv : kv.slice(0, i))] = i < 0 ? '1' : decodeURIComponent(kv.slice(i + 1));
  });

  // ---------------------------------------------------------------- DOM --
  function el(tag, id, parent) {
    var e = document.createElement(tag);
    if (id) { e.id = id; }
    (parent || document.body).appendChild(e);
    return e;
  }
  var root = el('div', 't-root');
  var video = el('video', 't-video', root);
  var canvas = el('canvas', 't-subs', root);
  var hud = el('pre', 't-hud', root);
  var menu = el('div', 't-menu', root);
  var panel = el('div', 't-panel', root);
  var transport = el('div', 't-transport', root);
  var toast = el('div', 't-toast', root);
  var runlog = el('pre', 't-runlog', root);
  transport.innerHTML = '<div class="title"></div><div class="bar"><div class="buf"></div><div class="played"></div></div><div class="time"></div>';

  function log(m) { if (g.console) { console.log('[test] ' + m); } }
  function say(m) {
    toast.textContent = m;
    toast.style.display = 'block';
    clearTimeout(say.t);
    say.t = setTimeout(function () { toast.style.display = 'none'; }, 2500);
  }
  function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }
  function now() { return Date.now(); }
  function assign(a, b) { var o = {}; var k; for (k in a) { o[k] = a[k]; } for (k in (b || {})) { o[k] = b[k]; } return o; }
  function esc(s) { return String(s).replace(/[&<>]/g, function (c) { return c === '&' ? '&amp;' : c === '<' ? '&lt;' : '&gt;'; }); }

  // ------------------------------------------------------------- config --
  var testConfig = {};   // RP_BASE + 'test-config.json' (optional): {licence:{url,secret,secretId}, streams:[...]}
  var assets = [];       // RP_BASE + 'assets/index.json' (optional): [{file, lang, label}]
  var audioAsset = false; // RP_BASE + 'audio-asset/manifest.mpd' (make-audio-asset.mjs): 3 audio tracks, clear
  function getJson(url) {
    return fetch(url, { cache: 'no-store' }).then(function (r) { return r.ok ? r.json() : null; }).catch(function () { return null; });
  }
  function getText(url) {
    return fetch(url, { cache: 'no-store' }).then(function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status + ' ' + url); } return r.text(); });
  }

  // ------------------------------------------------------------- player --
  var player = null;
  var tracks = null;
  var hooks = [];
  var runEvents = null;
  var lastStats = null;
  var counters = {};
  var curStream = null;

  function onEvent(json) {
    var e;
    try { e = JSON.parse(json); } catch (x) { return; }
    if (e.type === 'tracks_ready') { tracks = JSON.parse(player.tracksJson()); }
    if (e.type === 'stats') { lastStats = e; }
    counters[e.type] = (counters[e.type] || 0) + 1;
    if (e.type === 'buffering') { counters['buffering_' + e.reason] = (counters['buffering_' + e.reason] || 0) + 1; }
    if (runEvents && e.type !== 'position' && e.type !== 'stats') {
      runEvents.push({ t: now(), e: e });
      if (runEvents.length > 400) { runEvents.shift(); }
    }
    if (e.type === 'error') { log('error event ' + json); }
    for (var i = hooks.length - 1; i >= 0; i--) {
      var h = hooks[i];
      if (h.pred(e)) { hooks.splice(i, 1); clearTimeout(h.timer); h.resolve(e); }
    }
  }
  function waitFor(pred, timeoutMs) {
    return new Promise(function (resolve) {
      var h = { pred: pred, resolve: resolve };
      h.timer = setTimeout(function () {
        var i = hooks.indexOf(h);
        if (i >= 0) { hooks.splice(i, 1); }
        resolve(null);
      }, timeoutMs);
      hooks.push(h);
    });
  }
  function isType(t) { return function (e) { return e.type === t; }; }

  function release() {
    hooks.forEach(function (h) { clearTimeout(h.timer); h.resolve(null); });
    hooks = [];
    if (player) { try { player.release(); player.free(); } catch (e) { log('release: ' + e); } }
    player = null;
    tracks = null;
    lastStats = null;
    counters = {};
  }

  function startPlayer(stream, extraOpts, hostExtra) {
    release();
    var ts = RustPlayerTizen.testStream();
    var opts = assign(assign({}, stream.opts || {}), extraOpts || {});
    if (stream.licence) {
      opts.wrappedLicence = stream.licence;
    } else if (!stream.url) {
      opts.clearKeys = ts.clearKeys;
    }
    var c0 = performance.now();
    var host = assign({ onEvent: onEvent, onStage: function (name, ms) { var m = RustPlayerTizen.memoryStats(); log('stage ' + name + ' +' + Math.round(ms - c0) + ' ms (memory ' + Math.round(m.bytes / 1048576) + ' MiB, ' + m.grows + ' grows)'); } }, hostExtra || {});
    player = RustPlayerTizen.create(video, canvas, host);
    g.RP_PLAYER = player;
    curStream = stream;
    player.start(stream.url || ts.url, opts);
    log('start ' + stream.name + ' ' + JSON.stringify(opts, function (k, v) { return k === 'clearKeys' || k === 'secret' ? '…' : v; }));
    return player;
  }

  function freeMemMb() {
    try { return Math.round(tizen.systeminfo.getAvailableMemory() / 1048576); } catch (e) { return null; }
  }
  function dbg() {
    try { return JSON.parse(player.debugJson()); } catch (e) { return {}; }
  }

  // Opaque pixels on the subtitle canvas (sampled every 3rd px): count,
  // bounding box, mean colour.
  function ink() {
    var r = { count: 0, bbox: null, rgb: null, w: canvas.width, h: canvas.height };
    try {
      var w = canvas.width, h = canvas.height;
      var d = canvas.getContext('2d').getImageData(0, 0, w, h).data;
      var x0 = w, y0 = h, x1 = -1, y1 = -1, sr = 0, sg = 0, sb = 0, n = 0;
      for (var y = 0; y < h; y += 3) {
        for (var x = 0; x < w; x += 3) {
          var i = (y * w + x) * 4;
          if (d[i + 3] > 200) {
            n++;
            sr += d[i]; sg += d[i + 1]; sb += d[i + 2];
            if (x < x0) { x0 = x; } if (y < y0) { y0 = y; } if (x > x1) { x1 = x; } if (y > y1) { y1 = y; }
          }
        }
      }
      r.count = n;
      if (n) { r.bbox = [x0, y0, x1, y1]; r.rgb = [Math.round(sr / n), Math.round(sg / n), Math.round(sb / n)]; }
    } catch (e) { r.err = String(e); }
    return r;
  }

  // Ink present in the bottom 30 % of the subtitle canvas (sparse sample:
  // cheap enough to poll every animation frame on a TV).
  function bandInk() {
    try {
      var w = canvas.width, h = canvas.height, y0 = Math.floor(h * 0.7);
      var d = canvas.getContext('2d').getImageData(0, y0, w, h - y0).data;
      for (var i = 3; i < d.length; i += 4 * 7) { if (d[i] > 200) { return true; } }
    } catch (e) {}
    return false;
  }
  // From media position `fromMs`, poll each animation frame until the
  // band's ink is `want`; resolves {pos (media ms), wall (ms)} or null.
  function inkEdge(fromMs, want, timeoutMs) {
    return new Promise(function (resolve) {
      var t0 = null;
      (function poll() {
        if (!player) { return resolve(null); }
        var pos = player.positionMs();
        if (pos >= fromMs) {
          if (t0 === null) { t0 = now(); }
          if (bandInk() === want) { return resolve({ pos: Math.round(pos), wall: now() - t0 }); }
          if (now() - t0 > timeoutMs) { return resolve(null); }
        }
        requestAnimationFrame(poll);
      })();
    });
  }

  // Resolves with the ms it took for the clock to advance past `from` +
  // 150 ms, or null after `timeoutMs`.
  function waitAdvance(from, timeoutMs) {
    var t0 = now();
    return new Promise(function (resolve) {
      (function poll() {
        if (!player) { return resolve(null); }
        var c = player.clockPosition();
        if (c.advancing && c.positionMs > from + 150) { return resolve(now() - t0); }
        if (now() - t0 > timeoutMs) { return resolve(null); }
        setTimeout(poll, 50);
      })();
    });
  }

  // ------------------------------------------------------------ streams --
  function streams() {
    var list = [
      { id: 'auto', name: 'Test stream · ABR (SDR ladder)', opts: {} },
      { id: 'sdr1080', name: '1080p SDR (fixed)', opts: { videoPref: '1080', fixedVideo: true } },
      { id: 'hdr4k', name: '4K HDR10 (fixed)', opts: { hdr: true, videoPref: 'hdr', fixedVideo: true } },
      { id: 'hdrabr', name: 'HDR ladder · ABR', opts: { hdr: true } },
      { id: 'dv', name: 'Dolby Vision p8 (HDR10 base layer)', opts: { hdr: true, dolbyVision: true, videoPref: 'dv', fixedVideo: true } },
      { id: 'eac3', name: 'E-AC-3 5.1 audio', opts: { audioPassthrough: true } },
      { id: 'engine', name: 'Engine decrypt (no EME, fallback)', opts: { decryptInEngine: true } }
    ];
    if (audioAsset) {
      list.push({ id: 'audio3', name: 'Audio switch asset (AAC · E-AC-3 · AC-3, clear)', url: new URL(BASE + 'audio-asset/manifest.mpd', location.href).href, opts: {} });
    }
    if (testConfig.licence) {
      list.push({ id: 'wrapped', name: 'Wrapped licence v2 (' + (testConfig.licence.secretId ? 'sid' : 'blind') + ')', opts: {}, licence: testConfig.licence });
    }
    assets.forEach(function (a) { list.push({ id: 'ass-' + a.file, name: 'ASS · ' + (a.label || a.file), opts: { videoPref: '1080', fixedVideo: true }, ass: a }); });
    (testConfig.streams || []).forEach(function (s) { list.push(s); });
    return list;
  }
  function stream(id) { return streams().filter(function (s) { return s.id === id; })[0]; }

  // ---------------------------------------------------------------- ASS --
  function parseAssTimes(text) {
    var out = [];
    var re = /^Dialogue:\s*[^,]*,(\d+):(\d\d):(\d\d)[.:](\d\d)/gm;
    var m;
    while ((m = re.exec(text))) { out.push(((+m[1] * 60 + +m[2]) * 60 + +m[3]) * 1000 + +m[4] * 10); }
    out.sort(function (a, b) { return a - b; });
    return out;
  }
  // Start of the `spanMs` window holding the most dialogue events.
  function densestWindow(times, spanMs) {
    var best = 0, bestAt = times.length ? times[0] : 0, j = 0;
    for (var i = 0; i < times.length; i++) {
      while (times[j] < times[i] - spanMs) { j++; }
      if (i - j + 1 > best) { best = i - j + 1; bestAt = times[j]; }
    }
    return { startMs: bestAt, events: best };
  }
  async function attachAss(a) {
    var text = await getText(BASE + 'assets/' + encodeURIComponent(a.file));
    var times = parseAssTimes(text);
    var win = densestWindow(times, 30000);
    // the densest 30 s of the episode, moved to 0:02 of the 60 s test clip
    var offset = 2000 - win.startMs;
    var t = player.addExternalSubtitleTrack(text, { language: a.lang || 'und', label: a.file, timeOffsetMs: offset });
    player.selectSubtitle(t.adapt, t.repr);
    return { events: times.length, windowEvents: win.events, windowStartMs: win.startMs, offsetMs: offset, bytes: text.length };
  }

  // ---------------------------------------------------------- scenarios --
  function findVideo(pred) {
    if (!tracks) { return null; }
    for (var i = 0; i < tracks.video.length; i++) { if (pred(tracks.video[i])) { return tracks.video[i]; } }
    return null;
  }
  async function startAndPlay(ctx, s, opts, host) {
    var t0 = now();
    startPlayer(s || stream('auto'), opts, host);
    var playing = await waitFor(isType('playing'), 20000);
    ctx.metric('ttffMs', playing ? now() - t0 : null);
    ctx.check(playing, 'no "playing" within 20 s');
    return playing;
  }
  async function seekLatency(ctx, name, targetMs) {
    var t0 = now();
    player.seekTo(targetMs);
    var adv = await waitAdvance(Math.max(0, targetMs - 6500), 15000);
    var landed = player.positionMs();
    ctx.metric(name + 'LatencyMs', adv === null ? null : now() - t0);
    ctx.metric(name + 'LandedMs', Math.round(landed));
    ctx.check(adv !== null, name + ': playback did not resume within 15 s');
    // Tizen resumes at the previous keyframe: allow one 6 s segment.
    ctx.check(Math.abs(landed - targetMs) < 6500, name + ': landed ' + Math.round(landed) + ' ms for target ' + targetMs);
  }
  async function switchVideo(ctx, name, rep) {
    var t0 = now();
    var before = video.videoHeight;
    player.selectVideo(rep.adapt, rep.repr);
    var ch = await waitFor(function (e) { return e.type === 'track_changed' && e.kind === 'video' && e.representation_id === rep.id; }, 15000);
    var adv = await waitAdvance(player.positionMs() - 1000, 15000);
    ctx.metric(name + 'LatencyMs', ch && adv !== null ? now() - t0 : null);
    ctx.metric(name + 'Height', video.videoHeight + ' (was ' + before + ')');
    ctx.check(ch && adv !== null, name + ': switch to ' + rep.height + 'p did not play within 15 s');
  }
  function untilPos(ms, timeoutMs) {
    var t0 = now();
    return new Promise(function (resolve) {
      (function poll() {
        if (!player || now() - t0 > timeoutMs) { return resolve(false); }
        if (player.positionMs() >= ms) { return resolve(true); }
        setTimeout(poll, 100);
      })();
    });
  }

  // {id, name, manual?, run(ctx)}: ctx.metric(k, v), ctx.check(ok, reason)
  // (first failed check fails the scenario), ctx.skip(reason).
  var SCENARIOS = [
    { id: 'startup', name: 'Start: TTFF, low-start rung (≤720p), ABR climbs', run: async function (ctx) {
      // The rung of the FIRST video segment (by "playing" ABR may have climbed).
      var t0 = now();
      startPlayer(stream('auto'));
      var fv = await waitFor(function (e) { return e.type === 'track_changed' && e.kind === 'video'; }, 30000);
      var playing = counters.playing ? true : await waitFor(isType('playing'), 20000);
      ctx.metric('ttffMs', playing ? now() - t0 : null);
      ctx.check(playing, 'no "playing" within 20 s');
      var h = fv ? +(String(fv.label).match(/(\d+)p/) || [0, fv.label.indexOf('4K') >= 0 ? 2160 : 0])[1] : null;
      ctx.metric('startLabel', fv ? fv.label : null);
      ctx.metric('memoryStats', RustPlayerTizen.memoryStats());
      ctx.check(h !== null && h <= 720, 'start rung ' + (fv ? fv.label : '?') + ' > 720p');
      await sleep(14000);
      ctx.metric('heightAfter14s', dbg().videoH);
    } },
    { id: 'timeline', name: 'Edit lists: timeline shift, first position ≈ 0', run: async function (ctx) {
      startPlayer(stream('auto'));
      var ready = await waitFor(isType('ready'), 20000);
      var d = dbg();
      ctx.metric('shiftMs', d.shiftMs);
      ctx.metric('readyPositionMs', ready ? ready.position_ms : null);
      ctx.check(ready && ready.position_ms < 200, 'first position not ≈ 0');
      ctx.metric('avDriftMs', null);
      ctx.metric('avDriftNote', 'not measurable through MSE without the conformance beep/flash asset');
    } },
    { id: 'resume_pos', name: 'Resume: startPositionMs 30000', run: async function (ctx) {
      startPlayer(stream('auto'), { startPositionMs: 30000 });
      var ready = await waitFor(isType('ready'), 20000);
      ctx.metric('readyPositionMs', ready ? ready.position_ms : null);
      ctx.check(ready && Math.abs(ready.position_ms - 30000) < 6500, 'did not start near 30 s');
      ctx.check(await waitFor(isType('playing'), 10000), 'no playing');
    } },
    { id: 'resume_frac', name: 'Resume: startFraction 0.5', run: async function (ctx) {
      startPlayer(stream('auto'), { startFraction: 0.5 });
      var ready = await waitFor(isType('ready'), 20000);
      ctx.metric('readyPositionMs', ready ? ready.position_ms : null);
      ctx.check(ready && Math.abs(ready.position_ms - 30030) < 6500, 'did not start near 50 %');
    } },
    { id: 'start_paused', name: 'startPaused: preview frame, paused seek, then play', run: async function (ctx) {
      startPlayer(stream('auto'), { startPaused: true });
      ctx.check(await waitFor(isType('ready'), 20000), 'no ready');
      var playing = await waitFor(isType('playing'), 2500);
      ctx.check(!playing, 'played although startPaused');
      ctx.metric('previewReadyState', video.readyState);
      ctx.check(video.readyState >= 2, 'no preview frame (readyState ' + video.readyState + ')');
      player.seekTo(20000);
      await sleep(4000);
      ctx.metric('pausedSeekReadyState', video.readyState);
      ctx.metric('pausedSeekPositionMs', Math.round(player.positionMs()));
      ctx.check(video.paused && video.readyState >= 2, 'paused seek did not show a frame / not paused');
      player.play();
      ctx.check(await waitAdvance(player.positionMs(), 10000) !== null, 'play after the paused seek did not advance');
    } },
    { id: 'select_before_first_frame', name: 'Track selection right after start: no rebuild storm', run: async function (ctx) {
      var t0 = now();
      startPlayer(stream('auto'), { preferredAudioLanguage: 'en' });
      await waitFor(isType('tracks_ready'), 20000);
      if (tracks.audio.length) { player.selectAudio(tracks.audio[0].adapt, tracks.audio[0].repr); }
      if (tracks.text.length) { player.selectSubtitle(tracks.text[0].adapt, tracks.text[0].repr); }
      var playing = await waitFor(isType('playing'), 20000);
      await sleep(6000);
      ctx.metric('ttffMs', playing ? now() - t0 : null);
      ctx.metric('trackSwitchRebuilds', counters.buffering_track_switch || 0);
      ctx.metric('stalls', counters.buffering_stall || 0);
      ctx.check(playing, 'no playing');
      ctx.check((counters.buffering_track_switch || 0) <= 1 && (counters.buffering_stall || 0) <= 1, 'rebuild/stall storm');
    } },
    { id: 'seek', name: 'Seek: inside buffer, forward outside, back outside', run: async function (ctx) {
      await startAndPlay(ctx);
      await sleep(8000);
      await seekLatency(ctx, 'seekInBuffer', player.positionMs() + 4000);
      await seekLatency(ctx, 'seekForward', 45000);
      await sleep(3000);
      await seekLatency(ctx, 'seekBack', 5000);
      ctx.metric('dropped', dbg().framesDropped);
    } },
    { id: 'pause_soak', name: 'Pause/resume ×40 without drift or stalls', run: async function (ctx) {
      await startAndPlay(ctx);
      await sleep(3000);
      var p0 = player.positionMs(), playMs = 0, badHold = 0;
      for (var i = 0; i < 40; i++) {
        player.pause();
        await sleep(250);
        var held = player.positionMs();
        await sleep(250);
        if (Math.abs(player.positionMs() - held) > 50) { badHold++; }
        var t = now();
        player.play();
        await sleep(600);
        playMs += now() - t;
        if (player.positionMs() > 56000) { player.seekTo(3000); await sleep(1500); p0 = player.positionMs(); playMs = 0; }
      }
      var advanced = player.positionMs() - p0;
      ctx.metric('pauseHoldViolations', badHold);
      ctx.metric('advancedMs', Math.round(advanced));
      ctx.metric('wallPlayMs', playMs);
      ctx.metric('stalls', counters.buffering_stall || 0);
      ctx.check(badHold === 0, 'position moved while paused');
      ctx.check(advanced > playMs * 0.5, 'playback barely advanced across cycles');
    } },
    { id: 'abr_manual', name: 'Quality: 1080p → 480p → Auto (switch latency, no stall)', run: async function (ctx) {
      await startAndPlay(ctx);
      var r1080 = findVideo(function (v) { return v.height === 1080; });
      var r480 = findVideo(function (v) { return v.height === 480; });
      if (!r1080 || !r480) { return ctx.skip('no 1080p/480p rungs'); }
      await switchVideo(ctx, 'to1080', r1080);
      await sleep(3000);
      await switchVideo(ctx, 'to480', r480);
      await sleep(3000);
      player.selectVideoAuto();
      await sleep(12000);
      ctx.metric('heightAfterAuto', video.videoHeight);
      ctx.metric('stalls', counters.buffering_stall || 0);
    } },
    { id: 'hdr_sdr', name: 'HDR10 4K ↔ SDR 1080p both directions', run: async function (ctx) {
      await startAndPlay(ctx, stream('hdr4k'));
      ctx.metric('startHeight', video.videoHeight);
      var sdr = findVideo(function (v) { return v.height === 1080 && !v.dolbyVision && /^(hvc1|hev1)\.1/.test(v.codecs); });
      var hi = findVideo(function (v) { return v.height === 2160 && !v.dolbyVision; });
      if (!sdr || !hi) { return ctx.skip('no SDR 1080p / 4K rung here'); }
      await sleep(5000);
      await switchVideo(ctx, 'hdrToSdr', sdr);
      await sleep(5000);
      await switchVideo(ctx, 'sdrToHdr', hi);
      await sleep(5000);
      ctx.metric('dropped', dbg().framesDropped);
    } },
    { id: 'dv_p8', name: 'Dolby Vision p8 plays as HDR10 base layer', run: async function (ctx) {
      startPlayer(stream('dv'));
      await waitFor(isType('tracks_ready'), 20000);
      if (!findVideo(function (v) { return v.dolbyVision; })) { return ctx.skip('no playable DV rep (pruned here)'); }
      ctx.check(await waitFor(isType('playing'), 20000), 'no playing');
      await sleep(6000);
      var d = dbg();
      ctx.metric('rep', d.videoRep + ' ' + d.videoW + 'x' + d.videoH);
      ctx.metric('dropped', d.framesDropped);
      ctx.check(video.videoWidth >= 1920, 'picture ' + video.videoWidth);
    } },
    { id: 'audio_eac3', name: 'E-AC-3 audio (passthrough decided by the TV)', run: async function (ctx) {
      startPlayer(stream('eac3'));
      await waitFor(isType('tracks_ready'), 20000);
      if (!tracks.audio.some(function (a) { return a.codecs === 'ec-3' || a.codecs === 'ac-3'; })) { return ctx.skip('no (E-)AC-3 playable here'); }
      var ch = await waitFor(function (e) { return e.type === 'track_changed' && e.kind === 'audio'; }, 20000);
      ctx.metric('audioLabel', ch ? ch.label : null);
      ctx.check(await waitFor(isType('playing'), 20000), 'no playing');
      ctx.check(ch && /DD|E-AC|AC-3|ec-3/i.test(ch.label), 'audio is not (E-)AC-3: ' + (ch && ch.label));
    } },
    { id: 'audio_switch', name: 'Audio switch across every playable track, then seek', run: async function (ctx) {
      await startAndPlay(ctx, stream('audio3') || stream('auto'));
      if (tracks.audio.length < 2) { ctx.metric('audioTracks', tracks.audio.length); return ctx.skip('one audio track here'); }
      for (var i = 0; i < tracks.audio.length; i++) {
        var a = tracks.audio[(i + 1) % tracks.audio.length];
        var t0 = now();
        player.selectAudio(a.adapt, a.repr);
        var ch = await waitFor(function (e) { return e.type === 'track_changed' && e.kind === 'audio' && e.representation_id === a.id; }, 15000);
        var adv = await waitAdvance(player.positionMs() - 1000, 15000);
        ctx.metric('switch' + i + 'Ms', ch && adv !== null ? now() - t0 : null);
        ctx.check(ch && adv !== null, 'switch to ' + a.label + ' failed');
      }
      await seekLatency(ctx, 'seekAfterAudio', 30000);
    } },
    { id: 'aac96', name: '96 kHz AAC (the test stream) plays with sound', run: async function (ctx) {
      startPlayer(stream('auto'));
      var first = await waitFor(function (e) { return e.type === 'track_changed' && e.kind === 'audio'; }, 20000);
      ctx.metric('firstAudio', first ? first.label : null);
      await sleep(15000);
      var audio = runEvents.filter(function (x) { return x.e.type === 'track_changed' && x.e.kind === 'audio'; }).map(function (x) { return x.e.label; });
      ctx.metric('audioTracks', audio);
      ctx.metric('positionMs', Math.round(player.positionMs()));
      ctx.check(await waitAdvance(player.positionMs(), 8000) !== null, 'not playing after 15 s');
      ctx.check(first && /AAC/.test(first.label) && audio.length === 1, 'expected the AAC track throughout, got ' + JSON.stringify(audio));
    } },
    { id: 'start_gap', name: 'Start gap: audio starting 1 s late still plays (gap jump)', run: async function (ctx) {
      if (!audioAsset) { return ctx.skip('no audio-asset/ served'); }
      var t0 = now();
      startPlayer({ id: 'late', name: 'late audio', url: new URL(BASE + 'audio-asset/manifest-late.mpd', location.href).href, opts: {} });
      var playing = await waitFor(isType('playing'), 20000);
      var adv = playing ? await waitAdvance(player.positionMs(), 10000) : null;
      var d = dbg();
      ctx.metric('ttffMs', playing ? now() - t0 : null);
      ctx.metric('videoBuffered', d.videoBuffered);
      ctx.metric('audioBuffered', d.audioBuffered);
      ctx.metric('elementTime', d.elementTime);
      ctx.check(adv !== null, 'stuck: element time ' + d.elementTime + ', video [' + d.videoBuffered + '] audio [' + d.audioBuffered + ']');
      // The host must hear the start like any other: ready once, then
      // playing, and nothing that leaves a spinner up afterwards.
      var seq = runEvents.filter(function (x) { return /^(ready|playing|paused|buffering)$/.test(x.e.type); })
        .map(function (x) { return x.e.type + (x.e.reason ? ':' + x.e.reason : ''); });
      ctx.metric('stateEvents', seq);
      var readyCount = seq.filter(function (s) { return s === 'ready'; }).length;
      ctx.check(readyCount === 1, 'ready reported ' + readyCount + ' times');
      ctx.check(seq.length > 0 && seq[seq.length - 1] === 'playing', 'last state reported is ' + seq[seq.length - 1] + ', not playing');
    } },
    { id: 'subs_vtt', name: 'Subtitles: forced WebVTT on/off + ExoPlayer placement', run: async function (ctx) {
      startPlayer(stream('auto'), { startPositionMs: 44000 });
      await waitFor(isType('playing'), 20000);
      if (!tracks.text.length) { return ctx.skip('no text track'); }
      player.selectSubtitle(tracks.text[0].adapt, tracks.text[0].repr);
      await untilPos(49800, 20000); // cue 2: 49.300 → 51.219
      var k = ink();
      ctx.metric('ink', k);
      ctx.check(k.count > 0, 'cue not drawn');
      if (k.bbox) {
        // ExoPlayer geometry: 8 % bottom padding → text bottom ≈ 92 % of the picture.
        var bottom = k.bbox[3] / k.h;
        ctx.metric('textBottomFrac', +bottom.toFixed(3));
        ctx.check(bottom > 0.85 && bottom < 0.96, 'cue bottom at ' + bottom.toFixed(3) + ' of the height');
      }
      player.clearSubtitles();
      await sleep(400);
      ctx.check(ink().count === 0, 'cue still drawn after subtitles off');
    } },
    { id: 'subs_latency', name: 'Subtitle display latency vs cue start / end (forced VTT)', run: async function (ctx) {
      // Cues of the test stream's forced track (ms): 45880-47757, 49300-51219, 57517-58809.
      var cues = [[45880, 47757], [49300, 51219], [57517, 58809]];
      startPlayer(stream('auto'), { startPositionMs: 43000 });
      await waitFor(isType('playing'), 20000);
      if (!tracks.text.length) { return ctx.skip('no text track'); }
      player.selectSubtitle(tracks.text[0].adapt, tracks.text[0].repr);
      var res = [];
      for (var i = 0; i < cues.length && player; i++) {
        var on = await inkEdge(cues[i][0] - 600, true, 4000);
        var off = await inkEdge(cues[i][1] - 600, false, 4000);
        res.push({
          cueStartMs: cues[i][0], shownAtMs: on ? on.pos : null, showLatencyMs: on ? Math.round(on.pos - cues[i][0]) : null,
          cueEndMs: cues[i][1], hiddenAtMs: off ? off.pos : null, hideLatencyMs: off ? Math.round(off.pos - cues[i][1]) : null
        });
      }
      ctx.metric('cues', res);
      var worst = 0;
      res.forEach(function (r) {
        [r.showLatencyMs, r.hideLatencyMs].forEach(function (v) { if (v === null) { worst = Infinity; } else if (Math.abs(v) > worst) { worst = Math.abs(v); } });
      });
      ctx.metric('worstAbsLatencyMs', worst === Infinity ? null : worst);
      // One video frame at 24 fps is 42 ms; the overlay repaints on animation frames.
      ctx.check(worst <= 150, 'subtitle edge off by ' + worst + ' ms');
    } },
    { id: 'subs_style', name: 'Subtitle style: yellow, 1.3×', run: async function (ctx) {
      startPlayer(stream('auto'), { startPositionMs: 44000 });
      await waitFor(isType('playing'), 20000);
      if (!tracks.text.length) { return ctx.skip('no text track'); }
      player.selectSubtitle(tracks.text[0].adapt, tracks.text[0].repr);
      await untilPos(49600, 20000);
      var a = ink();
      player.setSubtitleStyle('yellow', 'black', 1.3);
      await sleep(500);
      var b = ink();
      ctx.metric('before', a);
      ctx.metric('after', b);
      ctx.check(b.rgb && b.rgb[2] < b.rgb[0] - 60, 'text not yellow');
      ctx.check(a.bbox && b.bbox && (b.bbox[3] - b.bbox[1]) > (a.bbox[3] - a.bbox[1]), 'text not larger');
    } },
    { id: 'subs_sidecar', name: 'Sidecar WebVTT via addExternalSubtitleTrack', run: async function (ctx) {
      await startAndPlay(ctx);
      var at = Math.floor(player.positionMs() / 1000) + 2;
      var tc = function (s) { var m = Math.floor(s / 60); s = s % 60; return '00:' + (m < 10 ? '0' : '') + m + ':' + (s < 10 ? '0' : '') + s + '.000'; };
      var vtt = 'WEBVTT\n\n' + tc(at) + ' --> ' + tc(at + 4) + '\nSidecar test cue \u2713\n';
      var t = player.addExternalSubtitleTrack(vtt, { language: 'cs', label: 'sidecar.vtt' });
      player.selectSubtitle(t.adapt, t.repr);
      await untilPos((at + 1) * 1000, 15000);
      var k = ink();
      ctx.metric('ink', k);
      ctx.check(k.count > 0, 'sidecar cue not drawn');
    } },
    { id: 'ass', name: 'ASS typesetting over 1080p (render cost, dropped frames)', run: async function (ctx) {
      if (!assets.length) { return ctx.skip('no ASS assets served (build.ps1 -AssDir)'); }
      for (var i = 0; i < assets.length; i++) {
        var a = assets[i];
        startPlayer(stream('auto'), { videoPref: '1080', fixedVideo: true });
        await waitFor(isType('tracks_ready'), 20000);
        var info = await attachAss(a);
        await waitFor(isType('playing'), 20000);
        var d0 = dbg(), maxBake = 0, samples = 0, inked = 0;
        var tEnd = now() + 30000;
        while (now() < tEnd && player) {
          await sleep(1000);
          var d = dbg();
          if (d.lastSlowCueBakeMs > maxBake) { maxBake = d.lastSlowCueBakeMs; }
          samples++;
          if (ink().count > 0) { inked++; }
        }
        var d1 = dbg();
        var key = 'ass' + i;
        ctx.metric(key + 'File', a.file);
        ctx.metric(key + 'Events', info.events + ' total, ' + info.windowEvents + ' in the played 30 s');
        ctx.metric(key + 'MaxSlowBakeMs', maxBake);
        ctx.metric(key + 'DroppedFrames', d1.framesDropped - d0.framesDropped);
        ctx.metric(key + 'DecodedFrames', d1.framesDecoded - d0.framesDecoded);
        ctx.metric(key + 'SecondsWithInk', inked + '/' + samples);
        ctx.check(inked > 0, a.file + ': nothing drawn');
      }
    } },
    { id: 'end', name: 'End of stream ("ended" counts as pass)', run: async function (ctx) {
      startPlayer(stream('auto'), { startPositionMs: 50000 });
      var end = await waitFor(isType('end_of_stream'), 30000);
      ctx.metric('endPositionMs', Math.round(player.positionMs()));
      ctx.check(end, 'no end_of_stream within 30 s');
    } },
    { id: 'link_unavailable', name: 'Typed error: link_unavailable from the intercept hook', expectsError: true, run: async function (ctx) {
      var n = 0;
      startPlayer(stream('auto'), {}, { intercept: function (url, kind) {
        if (kind === 'segment' && ++n > 3) { return { unavailable: 'test: link service down' }; }
        return undefined;
      } });
      var err = await waitFor(isType('error'), 25000);
      ctx.metric('error', err);
      ctx.check(err && err.kind === 'link_unavailable', 'expected link_unavailable');
    } },
    { id: 'http_404', name: 'Typed error: HTTP 404 on a segment', expectsError: true, run: async function (ctx) {
      var n = 0;
      startPlayer(stream('auto'), {}, { intercept: function (url, kind) {
        if (kind === 'segment' && ++n > 3) { return { url: BASE + 'no-such-segment.mp4' }; }
        return undefined;
      } });
      var err = await waitFor(isType('error'), 25000);
      ctx.metric('error', err);
      ctx.check(err && /^http_4/.test(err.kind), 'expected http_4xx');
    } },
    { id: 'outage', name: 'Network outage 6 s, then recovery (no fatal error)', run: async function (ctx) {
      var down = false;
      await startAndPlay(ctx, null, { buffer: { maxSecs: 8 } }, { intercept: function (url, kind) {
        if (down && kind === 'segment') { return { url: 'http://127.0.0.1:9/outage' }; }
        return undefined;
      } });
      await sleep(4000);
      down = true;
      await sleep(6000);
      down = false;
      var err = await waitFor(isType('error'), 12000);
      ctx.metric('retries', dbg().retries);
      ctx.metric('stalls', counters.buffering_stall || 0);
      ctx.check(!err, 'fatal error: ' + (err && err.detail));
      ctx.check(await waitAdvance(player.positionMs(), 10000) !== null, 'playback did not continue');
    } },
    { id: 'pruning', name: 'Capability pruning (DV off, AV1, Opus, AAC > 48 kHz on Tizen)', run: async function (ctx) {
      startPlayer(stream('auto'));
      await waitFor(isType('tracks_ready'), 20000);
      ctx.metric('video', tracks.video.map(function (x) { return x.codecs + ' ' + x.height; }));
      ctx.metric('audio', tracks.audio.map(function (x) { return x.codecs + ' #' + x.id; }));
      ctx.check(!tracks.video.some(function (x) { return /^(dvh|dvhe|av01)/.test(x.codecs) || x.dolbyVision; }), 'DV/AV1 offered with DV off');
      ctx.check(!tracks.audio.some(function (x) { return /opus/.test(x.codecs); }), 'Opus offered');
    } },
    { id: 'rate', name: 'Playback rate 0.95 / 1.05 / 1.5 (achieved over 8 s each)', run: async function (ctx) {
      await startAndPlay(ctx);
      await sleep(2000);
      var rates = [0.95, 1.05, 1.5], worst = 0;
      for (var i = 0; i < rates.length; i++) {
        player.setPlaybackRate(rates[i]);
        await sleep(1000); // settle
        var p0 = player.positionMs(), t0 = now();
        await sleep(8000);
        var ratio = (player.positionMs() - p0) / (now() - t0);
        ctx.metric('rate' + rates[i], +ratio.toFixed(3));
        ctx.metric('elementRate' + rates[i], video.playbackRate);
        worst = Math.max(worst, Math.abs(ratio - rates[i]));
        if (player.positionMs() > 40000) { player.seekTo(3000); await sleep(2000); }
      }
      player.setPlaybackRate(1.0);
      ctx.check(worst < 0.03, 'achieved rate off by up to ' + worst.toFixed(3));
    } },
    { id: 'wrapped', name: 'Wrapped licence v2 (test-config.json)', run: async function (ctx) {
      if (!testConfig.licence) { return ctx.skip('no licence in test-config.json'); }
      await startAndPlay(ctx, stream('wrapped'));
      ctx.metric('cdmKeys', dbg().cdmKeys);
    } },
    { id: 'long_play', name: 'Whole clip with memory samples', run: async function (ctx) {
      await startAndPlay(ctx);
      var mem = [], end = null;
      var done = waitFor(isType('end_of_stream'), 100000).then(function (e) { end = e || 'timeout'; });
      while (!end && player) {
        mem.push(freeMemMb());
        await Promise.race([done, sleep(5000)]);
      }
      ctx.metric('freeMemMb', mem);
      ctx.metric('dropped', dbg().framesDropped);
      ctx.metric('stalls', counters.buffering_stall || 0);
      ctx.check(end && end !== 'timeout', 'did not reach the end');
      var m = mem.filter(function (x) { return x !== null; });
      if (m.length) { ctx.check(Math.min.apply(null, m) > 30, 'free memory fell to ' + Math.min.apply(null, m) + ' MB'); }
    } },
    { id: 'lifecycle', name: 'Debug: create / play / release ×20 — memory + live-object census', debug: true, run: async function (ctx) {
      var rows = [];
      var mode = q.lcmode || 'play'; // play | create (no start) | manifest (release at tracks_ready)
      for (var i = 0; i < 20; i++) {
        var playing = null;
        if (mode === 'create') {
          release();
          player = RustPlayerTizen.create(video, canvas, { onEvent: onEvent });
        } else {
          startPlayer(stream('auto'));
          playing = await waitFor(isType(mode === 'manifest' ? 'tracks_ready' : 'playing'), 20000);
        }
        if (mode === 'play' && playing && i % 2 === 0 && tracks && tracks.text.length) {
          player.selectSubtitle(tracks.text[0].adapt, tracks.text[0].repr);
        }
        if (mode === 'play') { await sleep(3000); }
        release();
        await sleep(1500);
        var m = RustPlayerTizen.memoryStats();
        rows.push({ cycle: i + 1, playing: !!playing, memMiB: +(m.bytes / 1048576).toFixed(1), liveMiB: +(m.live / 1048576).toFixed(2), peakMiB: +(m.peak / 1048576).toFixed(1), grows: m.grows, census: m.census });
        log('lifecycle ' + JSON.stringify(rows[rows.length - 1]));
      }
      ctx.metric('cycles', rows);
      var last = rows[rows.length - 1], second = rows[1];
      var c = last.census || {};
      var leftovers = Object.keys(c).filter(function (k) { return c[k] !== 0; });
      ctx.metric('leftoverObjects', leftovers.map(function (k) { return k + '=' + c[k]; }));
      ctx.metric('liveGrowthMiB', +(last.liveMiB - second.liveMiB).toFixed(2));
      ctx.check(leftovers.length === 0, 'objects left after release: ' + leftovers.join(', '));
      ctx.check(last.liveMiB - second.liveMiB < 1, 'live heap grew ' + (last.liveMiB - second.liveMiB).toFixed(2) + ' MiB over 18 cycles');
    } },
    { id: 'visibility', name: 'Home → back (manual: press Home during playback, return)', manual: true, run: async function (ctx) {
      var seen = [];
      var h = function () { seen.push({ t: now(), hidden: document.hidden, pos: player ? Math.round(player.positionMs()) : null, paused: video.paused }); };
      document.addEventListener('visibilitychange', h);
      await startAndPlay(ctx);
      say('Press Home now, come back after ~15 s');
      var t0 = now();
      while (now() - t0 < 90000 && seen.length < 2) { await sleep(500); }
      document.removeEventListener('visibilitychange', h);
      ctx.metric('visibility', seen);
      ctx.check(seen.length >= 2, 'no hide/show seen');
      ctx.check(await waitAdvance(player.positionMs(), 10000) !== null, 'did not resume after return');
    } }
  ];

  // -------------------------------------------------------------- runner --
  var running = false;
  async function runScenarios(ids) {
    if (running) { return; }
    running = true;
    hideMenu();
    runlog.style.display = 'block';
    runlog.textContent = '';
    var report = {
      schema: REPORT_SCHEMA,
      runId: new Date().toISOString(),
      ua: navigator.userAgent,
      device: deviceInfo(),
      bundle: g.RP_BUNDLE_VERSION || null,
      scenarios: [],
      summary: { pass: 0, fail: 0, skip: 0 }
    };
    var list = SCENARIOS.filter(function (s) { return ids ? ids.indexOf(s.id) >= 0 : !s.manual && !s.debug; });
    for (var i = 0; i < list.length; i++) {
      var s = list[i];
      runlog.textContent += '\u25b6 ' + s.name + ' \u2026 ';
      var r = await runOne(s);
      report.scenarios.push(r);
      report.summary[r.status] = (report.summary[r.status] || 0) + 1;
      runlog.textContent += r.status.toUpperCase() + (r.reason ? ' \u2014 ' + r.reason : '') + '\n';
      postReport(report, false);
    }
    release();
    report.finishedAt = new Date().toISOString();
    postReport(report, true);
    g.RP_REPORT = report;
    runlog.textContent += '\nDONE: ' + report.summary.pass + ' pass, ' + report.summary.fail + ' fail, ' + report.summary.skip + ' skip\n(Back = menu)';
    running = false;
  }

  async function runOne(s) {
    var r = { id: s.id, name: s.name, status: 'pass', reason: null, durationMs: 0, metrics: {}, errors: [], memFreeMb: { start: freeMemMb(), end: null }, events: [] };
    var failed = null, skipped = null;
    var ctx = {
      metric: function (k, v) { r.metrics[k] = v; },
      check: function (cond, reason) { if (!cond && !failed) { failed = reason; } },
      skip: function (reason) { skipped = reason; }
    };
    runEvents = [];
    var t0 = now();
    var timeout = new Promise(function (res) { setTimeout(function () { res('timeout'); }, 180000); });
    try {
      var out = await Promise.race([s.run(ctx), timeout]);
      if (out === 'timeout') { failed = failed || 'scenario timed out (180 s)'; }
    } catch (e) {
      failed = failed || 'exception: ' + (e && e.message ? e.message : e);
    }
    r.durationMs = now() - t0;
    r.events = runEvents.slice(0, 120).map(function (x) { return { t: x.t - t0, e: x.e }; });
    r.errors = runEvents.filter(function (x) { return x.e.type === 'error'; }).map(function (x) { return x.e; });
    if (player) { r.debug = dbg(); r.stats = lastStats; }
    r.memFreeMb.end = freeMemMb();
    if (!failed && !skipped && r.errors.length && !s.expectsError) { failed = 'error event: ' + r.errors[0].kind + ' ' + r.errors[0].detail; }
    if (skipped) { r.status = 'skip'; r.reason = skipped; } else if (failed) { r.status = 'fail'; r.reason = failed; }
    runEvents = null;
    release();
    await sleep(800);
    return r;
  }

  function deviceInfo() {
    var d = { tizen: null, model: null, firmware: null, hdrTv: null };
    try { d.model = webapis.productinfo.getRealModel(); } catch (e) {}
    try { d.firmware = webapis.productinfo.getFirmware(); } catch (e) {}
    try { d.hdrTv = webapis.avinfo.isHdrTvSupport(); } catch (e) {}
    try { d.tizen = tizen.systeminfo.getCapability('http://tizen.org/feature/platform.version'); } catch (e) {}
    return d;
  }

  function postReport(report, final) {
    try {
      var x = new XMLHttpRequest();
      x.open('POST', (q.report || (BASE + 'report')) + (final ? '' : '?partial=1'));
      x.setRequestHeader('Content-Type', 'application/json');
      x.send(JSON.stringify(report));
    } catch (e) { log('report post failed: ' + e); }
  }

  // ---------------------------------------------------------------- menu --
  var menuItems = [];
  var menuFocus = 0;
  var mode = 'menu';
  function item(i, label, note) {
    return '<div class="item" data-i="' + i + '">' + esc(label) + (note ? '<span class="note">' + esc(note) + '</span>' : '') + '</div>';
  }
  function buildMenu() {
    menuItems = [];
    var ua = navigator.userAgent.match(/(Tizen [\d.]+|Chrome\/[\d]+)/g) || [];
    var html = '<h1>RustPlayer \u00b7 Tizen test</h1><div class="sub">' + esc((g.RP_BUNDLE_VERSION || '') + ' \u00b7 ' + ua.join(' ')) + '</div>';
    html += '<div class="sec">Automated</div>';
    menuItems.push({ act: function () { runScenarios(null); } });
    html += item(0, 'Run all scenarios \u2192 report', SCENARIOS.filter(function (s) { return !s.manual && !s.debug; }).length + ' scenarios');
    html += '<div class="sec">Streams</div>';
    streams().forEach(function (s) {
      html += item(menuItems.length, s.name, '');
      menuItems.push({ act: function () { play(s); } });
    });
    html += '<div class="sec">Single scenario</div>';
    SCENARIOS.forEach(function (s) {
      html += item(menuItems.length, s.name, s.manual ? 'manual' : s.debug ? 'debug' : '');
      menuItems.push({ act: function () { runScenarios([s.id]); } });
    });
    menu.innerHTML = html;
    focusMenu(menuFocus);
  }
  function focusMenu(i) {
    menuFocus = Math.max(0, Math.min(menuItems.length - 1, i));
    var nodes = menu.querySelectorAll('.item');
    for (var k = 0; k < nodes.length; k++) { nodes[k].className = 'item' + (k === menuFocus ? ' focus' : ''); }
    var f = nodes[menuFocus];
    if (f) { menu.scrollTop = Math.max(0, f.offsetTop - 420); }
  }
  function showMenu() { mode = 'menu'; menu.style.display = 'block'; panel.style.display = 'none'; transport.style.display = 'none'; buildMenu(); }
  function hideMenu() { mode = 'play'; menu.style.display = 'none'; }

  function play(s) {
    hideMenu();
    runlog.style.display = 'none';
    startPlayer(s);
    if (s.ass) {
      waitFor(isType('tracks_ready'), 20000).then(function () { return attachAss(s.ass); }).then(function (i) {
        say('ASS: ' + i.events + ' events, densest 30 s moved to 0:02');
      }).catch(function (e) { say('ASS: ' + e.message); });
    }
    showTransport();
  }

  // -------------------------------------------------------- track panel --
  var panelItems = [];
  var panelFocus = 0;
  var subStyle = { color: 'white', scale: 1.0 };
  function pItem(it) {
    var i = panelItems.length;
    panelItems.push(it);
    return '<div class="item' + (it.on ? ' on' : '') + '" data-i="' + i + '">' + esc(it.label) + '</div>';
  }
  function openPanel() {
    if (!player || !tracks) { return; }
    mode = 'panel';
    panelItems = [];
    var d = dbg();
    var html = '<div class="sec">Video</div>';
    html += pItem({ label: 'Auto', on: d.abrAuto, act: function () { player.selectVideoAuto(); } });
    tracks.video.forEach(function (v) {
      html += pItem({ label: v.label, on: !d.abrAuto && d.videoRep === v.id, act: function () { player.selectVideo(v.adapt, v.repr); } });
    });
    html += '<div class="sec">Audio</div>';
    tracks.audio.forEach(function (a) {
      html += pItem({ label: (a.lang || '?') + ' \u00b7 ' + a.label, on: d.audioRep === a.id, act: function () { player.selectAudio(a.adapt, a.repr); } });
    });
    html += '<div class="sec">Subtitles</div>';
    html += pItem({ label: 'Off', act: function () { player.clearSubtitles(); } });
    tracks.text.forEach(function (t) {
      html += pItem({ label: (t.lang || '?') + (t.forced ? ' (forced)' : '') + ' \u00b7 ' + t.label, act: function () { player.selectSubtitle(t.adapt, t.repr); } });
    });
    html += '<div class="sec">Subtitle style</div>';
    html += pItem({ label: 'Colour: ' + subStyle.color, act: function () { subStyle.color = subStyle.color === 'white' ? 'yellow' : 'white'; applyStyle(); } });
    html += pItem({ label: 'Size: ' + subStyle.scale + '\u00d7', act: function () { subStyle.scale = subStyle.scale === 1.0 ? 1.3 : subStyle.scale === 1.3 ? 0.8 : 1.0; applyStyle(); } });
    panel.innerHTML = html;
    panel.style.display = 'block';
    focusPanel(0);
  }
  function applyStyle() { player.setSubtitleStyle(subStyle.color, 'black', subStyle.scale); }
  function focusPanel(i) {
    panelFocus = Math.max(0, Math.min(panelItems.length - 1, i));
    var nodes = panel.querySelectorAll('.item');
    for (var k = 0; k < nodes.length; k++) { nodes[k].className = 'item' + (panelItems[k].on ? ' on' : '') + (k === panelFocus ? ' focus' : ''); }
  }
  function closePanel() { panel.style.display = 'none'; mode = 'play'; }

  // ----------------------------------------------------------- transport --
  function showTransport() {
    transport.style.display = 'block';
    clearTimeout(showTransport.t);
    showTransport.t = setTimeout(function () { if (player && !player.isPaused()) { transport.style.display = 'none'; } }, 4000);
  }
  function fmt(ms) { var s = Math.floor(ms / 1000); return Math.floor(s / 60) + ':' + ('0' + (s % 60)).slice(-2); }
  setInterval(function () {
    if (!player) { hud.textContent = ''; return; }
    var pos = player.positionMs(), dur = player.durationMs() || 1;
    var d = dbg();
    transport.querySelector('.title').textContent = curStream ? curStream.name : '';
    transport.querySelector('.played').style.width = (100 * pos / dur) + '%';
    transport.querySelector('.buf').style.width = Math.min(100, 100 * (pos + (d.bufferVideoMs || 0)) / dur) + '%';
    transport.querySelector('.time').textContent = fmt(pos) + ' / ' + fmt(dur) + (player.isPaused() ? '  \u275a\u275a' : '  \u25b6') +
      '     \u25b2 tracks \u00b7 \u25c0 \u25b6 seek \u00b7 OK play/pause \u00b7 Yellow HUD';
    if (hud.style.display !== 'none') {
      var mem = freeMemMb();
      hud.textContent = player.debugText() + '\nrep ' + d.videoRep + '  keys ' + d.cdmKeys + '  shift ' + d.shiftMs + ' ms  readyState ' + video.readyState +
        (video.error ? '  ERR ' + video.error.code : '') + (mem !== null ? '  free ' + mem + ' MB' : '') +
        (d.lastSlowCueBakeMs ? '  cue bake ' + d.lastSlowCueBakeMs + ' ms' : '');
    }
  }, 500);

  // Hold-to-scrub as on Android TV: ±2 s, ±10 s after 1.2 s held, ±30 s
  // after 2 s, ±60 s after 2.8 s; the seek is committed on key release.
  var scrub = null;
  function scrubStep(dir) {
    if (!scrub) { scrub = { since: now(), target: player.positionMs() }; }
    var held = now() - scrub.since;
    var step = held > 2800 ? 60000 : held > 2000 ? 30000 : held > 1200 ? 10000 : 2000;
    scrub.target = Math.max(0, Math.min(player.durationMs() - 1000, scrub.target + dir * step));
    say((dir > 0 ? '\u25b6\u25b6 ' : '\u25c0\u25c0 ') + fmt(scrub.target));
    showTransport();
  }
  function scrubCommit() { if (scrub) { player.seekTo(scrub.target); scrub = null; } }

  // ---------------------------------------------------------------- keys --
  var K = { LEFT: 37, UP: 38, RIGHT: 39, DOWN: 40, OK: 13, BACK: 10009, BACKSPACE: 8, ESC: 27, PLAYPAUSE: 10252, PLAY: 415, PAUSE: 19, RED: 403, GREEN: 404, YELLOW: 405, BLUE: 406, RW: 412, FF: 417 };
  document.addEventListener('keydown', function (e) {
    var c = e.keyCode;
    if (running) {
      if (c === K.BACK || c === K.BACKSPACE || c === K.ESC) { location.reload(); }
      return;
    }
    if (mode === 'menu') {
      if (c === K.UP) { focusMenu(menuFocus - 1); } else if (c === K.DOWN) { focusMenu(menuFocus + 1); }
      else if (c === K.OK) { menuItems[menuFocus].act(); }
      else if (c === K.BACK) { try { tizen.application.getCurrentApplication().exit(); } catch (x) {} }
      else { return; }
    } else if (mode === 'panel') {
      if (c === K.UP) { focusPanel(panelFocus - 1); } else if (c === K.DOWN) { focusPanel(panelFocus + 1); }
      else if (c === K.OK) { panelItems[panelFocus].act(); closePanel(); }
      else if (c === K.BACK || c === K.BACKSPACE || c === K.ESC || c === K.LEFT) { closePanel(); }
      else { return; }
    } else {
      if (!player) { showMenu(); return; }
      if (c === K.OK || c === K.PLAYPAUSE) { if (player.isPaused()) { player.play(); } else { player.pause(); } showTransport(); }
      else if (c === K.PLAY) { player.play(); } else if (c === K.PAUSE) { player.pause(); showTransport(); }
      else if (c === K.LEFT || c === K.RW) { scrubStep(-1); }
      else if (c === K.RIGHT || c === K.FF) { scrubStep(1); }
      else if (c === K.UP) { openPanel(); }
      else if (c === K.DOWN) { showTransport(); }
      else if (c === K.YELLOW || c === 89) { hud.style.display = hud.style.display === 'none' ? '' : 'none'; }
      else if (c === K.BACK || c === K.BACKSPACE || c === K.ESC) { release(); runlog.style.display = 'none'; showMenu(); }
      else { return; }
    }
    e.preventDefault();
  });
  document.addEventListener('keyup', function (e) {
    var c = e.keyCode;
    if ((c === K.LEFT || c === K.RIGHT || c === K.RW || c === K.FF) && mode === 'play' && player) { scrubCommit(); }
  });
  try {
    ['MediaPlayPause', 'MediaPlay', 'MediaPause', 'MediaRewind', 'MediaFastForward', 'ColorF0Red', 'ColorF1Green', 'ColorF2Yellow', 'ColorF3Blue'].forEach(function (k) {
      tizen.tvinputdevice.registerKey(k);
    });
  } catch (e) {}

  // ---------------------------------------------------------------- boot --
  Promise.all([
    RustPlayerTizen.load(BASE),
    getJson(BASE + 'test-config.json').then(function (c) { testConfig = c || {}; }),
    getJson(BASE + 'assets/index.json').then(function (a) { assets = a || []; }),
    fetch(BASE + 'audio-asset/manifest.mpd', { cache: 'no-store' }).then(function (r) { audioAsset = r.ok; }, function () {})
  ]).then(function () {
    if (q.log) { RustPlayerTizen.setLogLevel(q.log); }
    showMenu();
    if (q.run) { runScenarios(q.run === 'all' ? null : q.run.split(',')); }
  }, function (e) {
    menu.innerHTML = '<h1>load failed</h1><div class="sub">' + esc(e && e.message ? e.message : e) + '</div>';
  });
  g.RP_TEST = { run: runScenarios, scenarios: SCENARIOS, streams: streams };
})(typeof window !== 'undefined' ? window : this);
