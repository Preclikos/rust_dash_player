// RustPlayerTizen: the engine's MSE + EME player for TVs without WebCodecs.
// Load polyfills.js and pkg/rustplayer_tizen.js (wasm-bindgen, no-modules)
// first. ES5 on purpose (Chromium 56+).
//
//   RustPlayerTizen.load(baseUrl).then(function () {
//     var p = RustPlayerTizen.create(videoEl, canvasEl, {
//       onEvent: function (json) { ... },              // unified event JSON
//       intercept: function (url, kind) { ... },       // optional: {url, headers} | {unavailable}
//       resolveKey: function (kidHex) { ... }          // optional: keyHex (or a promise)
//     });
//     p.start(manifestUrl, { clearKeys: {...} | wrappedLicence: {url, secret, secretId},
//                            startPositionMs, startPaused, preferredAudioLanguage, ... });
//   });
(function (g) {
  'use strict';
  // The no-modules glue declares `let wasm_bindgen` at script top level: a
  // global binding, but not a property of window.
  /* global wasm_bindgen */
  function glue() { return typeof wasm_bindgen === 'function' ? wasm_bindgen : g.wasm_bindgen; }
  var loading = null;
  var assWorker = null;
  var loadedBase = '';

  // Runs inside the ASS Worker, after the polyfills and the ASS module's
  // wasm-bindgen glue (`wasm_bindgen` is that module's in the worker's scope).
  var ASS_WORKER_JS = [
    'var renderer = null, queue = [];',
    'function handle(m) {',
    '  if (m.type === "script") { renderer.loadScript(m.id, m.text, m.offset); }',
    '  else if (m.type === "font") { renderer.addFont(m.bytes); }',
    '  else if (m.type === "render") {',
    '    var out;',
    '    try { out = renderer.render(m.script, m.events, m.time, m.w, m.h, m.par, m.coeff, m.sw, m.sh, m.relayout); }',
    '    catch (e) { out = { kind: "empty", error: String(e) }; }',
    '    self.postMessage({ id: m.id, out: out }, out.rgba ? [out.rgba.buffer] : []);',
    '  }',
    '}',
    'self.onmessage = function (e) {',
    '  var m = e.data;',
    '  if (m.type === "init") {',
    '    wasm_bindgen({ module_or_path: m.wasm }).then(function () {',
    '      renderer = new wasm_bindgen.AssWorker();',
    '      for (var i = 0; i < queue.length; i++) { handle(queue[i]); }',
    '      queue = [];',
    '      self.postMessage({ ready: true });',
    '    }, function (err) { self.postMessage({ failed: String(err) }); });',
    '    return;',
    '  }',
    '  if (renderer) { handle(m); } else { queue.push(m); }',
    '};'
  ].join('\n');

  // Compiled-module cache: a TV spends seconds compiling the module, so the
  // compiled WebAssembly.Module is kept in IndexedDB (structured clone of a
  // Module) under the bundle version. Engines that cannot clone a Module
  // (newer Chromium removed it) simply miss every time.
  var DB = 'rustplayer-wasm', STORE = 'modules';
  function idb() {
    return new Promise(function (resolve, reject) {
      if (!g.indexedDB) { return reject(new Error('no IndexedDB')); }
      var r = g.indexedDB.open(DB, 1);
      r.onupgradeneeded = function () { r.result.createObjectStore(STORE); };
      r.onsuccess = function () { resolve(r.result); };
      r.onerror = function () { reject(r.error); };
    });
  }
  function cacheGet(key) {
    return idb().then(function (db) {
      return new Promise(function (resolve) {
        var q = db.transaction(STORE, 'readonly').objectStore(STORE).get(key);
        q.onsuccess = function () { resolve(q.result instanceof WebAssembly.Module ? q.result : null); };
        q.onerror = function () { resolve(null); };
      });
    }).catch(function () { return null; });
  }
  function cachePut(key, mod) {
    idb().then(function (db) {
      var st = db.transaction(STORE, 'readwrite').objectStore(STORE);
      st.clear();
      try {
        st.put(mod, key);
        if (g.console) { console.log('[rustplayer] compiled module cached'); }
      } catch (e) {
        if (g.console) { console.log('[rustplayer] module cache unavailable: ' + (e && e.name)); }
      }
    }).catch(function () {});
  }
  var api = {
    stages: {},
    load: function (baseUrl) {
      if (loading) { return loading; }
      var wb = glue();
      if (typeof wb !== 'function') {
        return Promise.reject(new Error('rustplayer_tizen.js (wasm-bindgen glue) is not loaded'));
      }
      var base = baseUrl || '';
      if (base && base.charAt(base.length - 1) !== '/') { base += '/'; }
      loadedBase = base;
      // Fetch and compile here rather than in the glue, so each stage is
      // timed (a 2019 TV spends seconds compiling the module).
      var t0 = performance.now();
      var stage = function (name) {
        api.stages[name] = Math.round(performance.now() - t0);
        if (g.console) { console.log('[rustplayer] load stage ' + name + ' +' + api.stages[name] + ' ms'); }
      };
      var key = g.RP_BUNDLE_VERSION ? 'rustplayer_tizen@' + g.RP_BUNDLE_VERSION : null;
      var fresh = function () {
        return fetch(base + 'pkg/rustplayer_tizen_bg.wasm').then(function (r) {
          if (!r.ok) { throw new Error('wasm HTTP ' + r.status); }
          return r.arrayBuffer();
        }).then(function (buf) {
          api.wasmBytes = buf.byteLength;
          stage('fetched');
          return WebAssembly.compile(buf);
        }).then(function (mod) {
          stage('compiled');
          if (key) { cachePut(key, mod); }
          return mod;
        });
      };
      loading = (key ? cacheGet(key) : Promise.resolve(null)).then(function (mod) {
        if (mod) {
          api.moduleCache = 'hit';
          stage('module_from_cache');
          return mod;
        }
        api.moduleCache = key ? 'miss' : 'off';
        return fresh();
      }).then(function (mod) {
        return wb({ module_or_path: mod });
      }).then(function () {
        stage('instantiated');
        api.TizenPlayer = wb.TizenPlayer;
        return api;
      });
      return loading;
    },
    create: function (video, canvas, host) {
      if (!api.TizenPlayer) { throw new Error('RustPlayerTizen.load() first'); }
      return new api.TizenPlayer(video, canvas || null, host || {});
    },
    // The ASS renderer module in a Worker (called by the player on the first
    // ASS track). Everything is fetched here, through the page's fetch — the
    // host gates code requests by a token the page's fetch/XHR hook appends,
    // which a `new Worker(url)` / importScripts() would not carry — and the
    // Worker runs from a Blob URL with the wasm bytes handed over.
    startAssWorker: function () {
      if (assWorker) { return assWorker; }
      var text = function (r) { if (!r.ok) { throw new Error('HTTP ' + r.status + ' ' + r.url); } return r.text(); };
      var t0 = performance.now();
      assWorker = Promise.all([
        fetch(loadedBase + 'polyfills.js').then(text),
        fetch(loadedBase + 'pkg/rustplayer_tizen_ass.js').then(text),
        fetch(loadedBase + 'pkg/rustplayer_tizen_ass_bg.wasm').then(function (r) {
          if (!r.ok) { throw new Error('HTTP ' + r.status + ' ass wasm'); }
          return r.arrayBuffer();
        })
      ]).then(function (r) {
        var src = r[0] + '\n' + r[1] + '\n' + ASS_WORKER_JS;
        var url = URL.createObjectURL(new Blob([src], { type: 'text/javascript' }));
        var w = new Worker(url);
        var bytes = r[2].byteLength;
        return new Promise(function (resolve, reject) {
          w.onmessage = function (e) {
            var d = e.data || {};
            if (d.ready) {
              w.onmessage = null;
              if (g.console) { console.log('[rustplayer] ASS module ready +' + Math.round(performance.now() - t0) + ' ms (' + bytes + ' B wasm)'); }
              resolve(w);
            } else if (d.failed) { reject(new Error(d.failed)); }
          };
          w.onerror = function (e) { reject(new Error(e.message || 'ASS worker error')); };
          w.postMessage({ type: 'init', wasm: r[2] }, [r[2]]);
        });
      });
      return assWorker;
    },
    testStream: function () { return glue().testStream(); },
    // {grows, bytes}: wasm memory.grow calls so far and memory size.
    memoryStats: function () { return glue().memoryStats(); },
    setLogLevel: function (level) { glue().setLogLevel(level); }
  };
  g.RustPlayerTizen = api;
})(typeof window !== 'undefined' ? window : this);
