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
    testStream: function () { return glue().testStream(); },
    // {grows, bytes}: wasm memory.grow calls so far and memory size.
    memoryStats: function () { return glue().memoryStats(); },
    setLogLevel: function (level) { glue().setLogLevel(level); }
  };
  g.RustPlayerTizen = api;
})(typeof window !== 'undefined' ? window : this);
