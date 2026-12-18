// Demo / test harness for RustPlayerTizen, for the TV (remote) and desktop
// Chrome (keyboard). ES5. Loaded by the Tizen shell from manifest.json, or
// by demo.html on a desktop.
//
// Config (all optional) from window.RP_DEMO or the query string:
//   url        manifest URL (default: the bundled test stream + its clearKeys)
//   licence, secret, sid   wrapped licence v2 instead of raw clearKeys
//   start      start position, ms        paused=1   start paused
//   audio      preferred audio language   subs       preferred subtitle language
//   surround=1 prefer E-AC-3              hdr=1      allow HDR rungs
//   engine=1   decrypt in the engine instead of EME ClearKey
//   report     URL that receives a JSON test report (POST), see runScript
//   script     comma list of steps for unattended runs, e.g.
//              "wait:8,seek:120000,wait:6,audio:next,wait:6,sub:0,wait:5,pause,wait:2,play,wait:4,report"
//
// Keys: OK/Enter play-pause · ←/→ seek ∓10 s · ↑ next audio · ↓ next subtitle
// (then off) · Red/R next video rung (manual) · Green/G auto · Yellow/Y HUD ·
// Back/Backspace release.
(function (g) {
  'use strict';
  var cfg = g.RP_DEMO || {};
  (location.search || '').replace(/^\?/, '').split('&').forEach(function (kv) {
    if (!kv) { return; }
    var i = kv.indexOf('=');
    var k = decodeURIComponent(i < 0 ? kv : kv.slice(0, i));
    cfg[k] = i < 0 ? '1' : decodeURIComponent(kv.slice(i + 1));
  });
  var base = cfg.base || g.RP_BASE || '';
  if (cfg.trace) { installTrace(); }

  // ?trace=1: log every MSE / EME call the player makes (debugging).
  function installTrace() {
    var t0 = Date.now();
    var say = function (m) { console.log('[trace +' + (Date.now() - t0) + 'ms] ' + m); };
    var sbId = function (sb) { if (!sb.__id) { sb.__id = 'sb' + (installTrace.n = (installTrace.n || 0) + 1); } return sb.__id; };
    var SB = SourceBuffer.prototype;
    var app = SB.appendBuffer;
    SB.appendBuffer = function (d) {
      var u = d instanceof ArrayBuffer ? new Uint8Array(d) : new Uint8Array(d.buffer, d.byteOffset, d.byteLength);
      var head = String.fromCharCode(u[4], u[5], u[6], u[7]);
      var h = 0x811c9dc5;
      for (var i = 0; i < Math.min(u.length, 4096); i++) { h = Math.imul(h ^ u[i], 0x01000193) >>> 0; }
      say(sbId(this) + '.appendBuffer(' + u.length + ' B, first box ' + head + ', fnv ' + h.toString(16) + ') tso=' + this.timestampOffset);
      if (u.length < 2000) { var hx = ''; for (var j = 0; j < u.length; j++) { hx += (u[j] < 16 ? '0' : '') + u[j].toString(16); } say('hex ' + hx); }
      return app.call(this, d);
    };
    var rem = SB.remove;
    SB.remove = function (a, b) { say(sbId(this) + '.remove(' + a + ',' + b + ')'); return rem.call(this, a, b); };
    var abo = SB.abort;
    SB.abort = function () { say(sbId(this) + '.abort()'); return abo.call(this); };
    var add = MediaSource.prototype.addSourceBuffer;
    MediaSource.prototype.addSourceBuffer = function (m) { var sb = add.call(this, m); say('addSourceBuffer(' + m + ') -> ' + sbId(sb)); return sb; };
    var ct = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'currentTime');
    Object.defineProperty(HTMLMediaElement.prototype, 'currentTime', { get: ct.get, set: function (v) { say('currentTime = ' + v); ct.set.call(this, v); } });
    var src = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'src');
    Object.defineProperty(HTMLMediaElement.prototype, 'src', { get: src.get, set: function (v) { say('src = ' + v); src.set.call(this, v); } });
    var smk = HTMLMediaElement.prototype.setMediaKeys;
    HTMLMediaElement.prototype.setMediaKeys = function (k) { say('setMediaKeys'); return smk.call(this, k); };
    var play = HTMLMediaElement.prototype.play;
    HTMLMediaElement.prototype.play = function () { say('play()'); return play.call(this); };
    var pause = HTMLMediaElement.prototype.pause;
    HTMLMediaElement.prototype.pause = function () { say('pause()'); return pause.call(this); };
    var upd = MediaKeySession.prototype.update;
    MediaKeySession.prototype.update = function (r) { say('session.update(' + r.byteLength + ' B)'); return upd.call(this, r); };
    var gr = MediaKeySession.prototype.generateRequest;
    MediaKeySession.prototype.generateRequest = function (t, d) { say('generateRequest(' + t + ')'); return gr.call(this, t, d); };
  }

  var root = document.createElement('div');
  root.id = 'rp-root';
  var video = document.createElement('video');
  video.id = 'rp-video';
  var canvas = document.createElement('canvas');
  canvas.id = 'rp-subs';
  var hud = document.createElement('pre');
  hud.id = 'rp-hud';
  root.appendChild(video);
  root.appendChild(canvas);
  root.appendChild(hud);
  document.body.appendChild(root);

  var events = [];
  var counts = {};
  var lastError = null;
  var tracks = null;
  var player = null;
  var hudOn = true;
  var subIndex = -1;
  var audioIndex = 0;
  var videoIndex = -1;
  var t0 = Date.now();

  function log(msg) {
    if (g.console) { console.log('[demo] ' + msg); }
  }

  function onEvent(json) {
    var e;
    try { e = JSON.parse(json); } catch (x) { return; }
    counts[e.type] = (counts[e.type] || 0) + 1;
    if (e.type !== 'position' && e.type !== 'stats') {
      events.push({ t: Date.now() - t0, e: e });
      log(json);
    }
    if (e.type === 'tracks_ready') {
      tracks = JSON.parse(player.tracksJson());
      log('tracks: ' + tracks.video.length + ' video, ' + tracks.audio.length + ' audio, ' + tracks.text.length + ' text');
    }
    if (e.type === 'error') { lastError = e; }
    if (e.type === 'stats') { g.RP_LAST_STATS = e; }
  }

  function start() {
    var ts = RustPlayerTizen.testStream();
    var opts = {
      startPositionMs: cfg.start ? +cfg.start : undefined,
      startPaused: cfg.paused === '1',
      preferredAudioLanguage: cfg.audio,
      preferredSubtitleLanguage: cfg.subs,
      audioPassthrough: cfg.surround === '1',
      hdr: cfg.hdr === '1',
      decryptInEngine: cfg.engine === '1',
      noAudio: cfg.noaudio === '1'
    };
    if (cfg.licence) {
      opts.wrappedLicence = { url: cfg.licence, secret: cfg.secret, secretId: cfg.sid };
    } else if (!cfg.url) {
      opts.clearKeys = ts.clearKeys;
    }
    var c0 = performance.now();
    player = RustPlayerTizen.create(video, canvas, {
      onEvent: onEvent,
      onStage: function (name, ms) { log('stage ' + name + ' +' + Math.round(ms - c0) + ' ms after create'); },
      intercept: g.RP_INTERCEPT || undefined,
      resolveKey: g.RP_RESOLVE_KEY || undefined
    });
    g.RP_PLAYER = player;
    player.start(cfg.url || ts.url, opts);
    log('start ' + (cfg.url || ts.url) + (cfg.licence ? ' (wrapped licence)' : ''));
  }

  function nextAudio() {
    if (!tracks || !tracks.audio.length) { return; }
    audioIndex = (audioIndex + 1) % tracks.audio.length;
    var a = tracks.audio[audioIndex];
    player.selectAudio(a.adapt, a.repr);
  }
  function nextSub() {
    if (!tracks || !tracks.text.length) { return; }
    subIndex++;
    if (subIndex >= tracks.text.length) { subIndex = -1; player.clearSubtitles(); return; }
    var t = tracks.text[subIndex];
    player.selectSubtitle(t.adapt, t.repr);
  }
  function nextVideo() {
    if (!tracks || !tracks.video.length) { return; }
    videoIndex = (videoIndex + 1) % tracks.video.length;
    var v = tracks.video[videoIndex];
    player.selectVideo(v.adapt, v.repr);
  }

  function report(extra) {
    var r = {
      ua: navigator.userAgent,
      elapsedMs: Date.now() - t0,
      positionMs: player ? player.positionMs() : 0,
      durationMs: player ? player.durationMs() : 0,
      counts: counts,
      lastError: lastError,
      stats: g.RP_LAST_STATS || null,
      debug: player ? player.debugText() : '',
      events: events.slice(-80),
      video: { paused: video.paused, readyState: video.readyState, w: video.videoWidth, h: video.videoHeight },
      subsCanvasInk: canvasInk()
    };
    if (extra) { for (var k in extra) { r[k] = extra[k]; } }
    g.RP_REPORT = r;
    if (cfg.report) {
      var x = new XMLHttpRequest();
      x.open('POST', cfg.report);
      x.setRequestHeader('Content-Type', 'application/json');
      x.send(JSON.stringify(r));
    }
    log('report ' + JSON.stringify({ pos: r.positionMs, counts: counts, err: lastError }));
    return r;
  }

  // Non-transparent pixels on the subtitle canvas (is a cue drawn?).
  function canvasInk() {
    try {
      var c = canvas.getContext('2d');
      var d = c.getImageData(0, 0, canvas.width, canvas.height).data;
      var n = 0;
      for (var i = 3; i < d.length; i += 16) { if (d[i] > 0) { n++; } }
      return n;
    } catch (e) { return -1; }
  }

  function runScript(spec) {
    var steps = spec.split(',');
    var marks = [];
    function step(i) {
      if (i >= steps.length) { return; }
      var s = steps[i].split(':');
      var op = s[0], arg = s[1];
      var next = function () { step(i + 1); };
      var mark = function (name) {
        marks.push({ step: steps[i], positionMs: player.positionMs(), t: Date.now() - t0, paused: video.paused, ink: canvasInk(), w: video.videoWidth, h: video.videoHeight });
        log('step ' + steps[i] + ' at ' + Math.round(player.positionMs()) + ' ms');
        return name;
      };
      if (op === 'wait') { setTimeout(function () { mark(); next(); }, +arg * 1000); return; }
      if (op === 'seek') { player.seekTo(+arg); }
      else if (op === 'pause') { player.pause(); }
      else if (op === 'play') { player.play(); }
      else if (op === 'audio') { nextAudio(); }
      else if (op === 'sub') { var t = tracks.text[+arg]; if (t) { subIndex = +arg; player.selectSubtitle(t.adapt, t.repr); } }
      else if (op === 'nosub') { player.clearSubtitles(); }
      else if (op === 'video') { var v = tracks.video[+arg]; if (v) { player.selectVideo(v.adapt, v.repr); } }
      else if (op === 'auto') { player.selectVideoAuto(); }
      else if (op === 'rate') { player.setPlaybackRate(+arg); }
      else if (op === 'report') { report({ marks: marks }); }
      else if (op === 'release') { player.release(); }
      mark();
      next();
    }
    step(0);
  }

  document.addEventListener('keydown', function (e) {
    if (!player) { return; }
    switch (e.keyCode) {
      case 13: case 32: case 10252: if (player.isPaused()) { player.play(); } else { player.pause(); } break;
      case 37: case 412: player.seekTo(Math.max(0, player.positionMs() - 10000)); break;
      case 39: case 417: player.seekTo(player.positionMs() + 10000); break;
      case 38: nextAudio(); break;
      case 40: nextSub(); break;
      case 403: case 82: nextVideo(); break;
      case 404: case 71: player.selectVideoAuto(); break;
      case 405: case 89: hudOn = !hudOn; hud.style.display = hudOn ? '' : 'none'; break;
      case 10009: case 8:
        player.release();
        try { tizen.application.getCurrentApplication().exit(); } catch (x) {}
        break;
      default: return;
    }
    e.preventDefault();
  });
  try {
    ['MediaPlayPause', 'MediaRewind', 'MediaFastForward', 'ColorF0Red', 'ColorF1Green', 'ColorF2Yellow'].forEach(function (k) {
      tizen.tvinputdevice.registerKey(k);
    });
  } catch (e) {}

  setInterval(function () {
    if (player && hudOn) { hud.textContent = player.debugText(); }
  }, 500);

  RustPlayerTizen.load(base).then(function () {
    if (cfg.log) { RustPlayerTizen.setLogLevel(cfg.log); }
    start();
    if (cfg.script) { runScript(cfg.script); }
  }, function (e) {
    hud.textContent = 'load failed: ' + (e && e.message ? e.message : e);
    log(hud.textContent);
  });
  g.RP_DEMO_API = { report: report, runScript: runScript, nextAudio: nextAudio, nextSub: nextSub };
})(typeof window !== 'undefined' ? window : this);
