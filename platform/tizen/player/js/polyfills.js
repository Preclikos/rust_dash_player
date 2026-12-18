// Polyfills for Chromium 56-63 (Samsung Tizen 4/5 TVs), loaded before the
// wasm-bindgen glue. ES5 on purpose.
(function (g) {
  'use strict';
  if (typeof g.globalThis === 'undefined') { g.globalThis = g; }
  if (typeof g.queueMicrotask !== 'function') {
    g.queueMicrotask = function (cb) { Promise.resolve().then(cb); };
  }
  // reqwest's fetch backend creates an AbortController per request and
  // passes its signal to fetch(). Chromium < 66 has neither; its fetch()
  // ignores the unknown `signal` member, so a stand-in that only records the
  // abort is enough (a dropped download is simply no longer read).
  if (typeof g.AbortController !== 'function') {
    var Signal = function () { this.aborted = false; this.reason = undefined; this.onabort = null; this._l = []; };
    Signal.prototype.addEventListener = function (t, f) { if (t === 'abort') { this._l.push(f); } };
    Signal.prototype.removeEventListener = function (t, f) {
      var i = this._l.indexOf(f); if (i >= 0) { this._l.splice(i, 1); }
    };
    Signal.prototype.throwIfAborted = function () { if (this.aborted) { throw this.reason; } };
    var Controller = function () { this.signal = new Signal(); };
    Controller.prototype.abort = function (reason) {
      var s = this.signal;
      if (s.aborted) { return; }
      s.aborted = true;
      s.reason = reason;
      var ev = { type: 'abort', target: s };
      if (typeof s.onabort === 'function') { try { s.onabort(ev); } catch (e) {} }
      for (var i = 0; i < s._l.length; i++) { try { s._l[i](ev); } catch (e) {} }
    };
    g.AbortController = Controller;
    g.AbortSignal = Signal;
  }
})(typeof window !== 'undefined' ? window : this);
