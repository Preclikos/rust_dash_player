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
      loading = fetch(base + 'pkg/rustplayer_tizen_bg.wasm').then(function (r) {
        if (!r.ok) { throw new Error('wasm HTTP ' + r.status); }
        return r.arrayBuffer();
      }).then(function (buf) {
        api.wasmBytes = buf.byteLength;
        stage('fetched');
        return WebAssembly.compile(buf);
      }).then(function (mod) {
        stage('compiled');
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
    setLogLevel: function (level) { glue().setLogLevel(level); }
  };
  g.RustPlayerTizen = api;
})(typeof window !== 'undefined' ? window : this);
