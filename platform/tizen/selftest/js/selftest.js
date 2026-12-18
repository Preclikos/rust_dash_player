// Wasm toolchain self-test for the TV: stage timings (fetch, compile,
// instantiate) and every check of src/cases.rs against the values the same
// code gives natively. Logs to the console (the shell forwards it) and
// POSTs {schema:"selftest-1", ...} to RP_BASE + 'report'. ES5.
(function (g) {
  'use strict';
  var BASE = g.RP_BASE || '';
  var EXPECTED = {"fmt_ints":"6148914691236517205 deadbeef00000 -12345678901234","fmt_float":"3.142 0.30000000000000004 6.02e23","u64_mul":"17134975602244166689","u64_div_rem":"21945154 1656233809","i64_div_rem":"1587460319 -371","u64_shifts":"3853319725962493952 596523 18446744073709551526","u64_rotate":"3853319726573333745 4345233048330639915","u64_bits":"7 4 32","i64_cmp":"1 1 9223372036854775807","f64_i64":"1000000000000000 -2500000000000 1317624576693539300 18446744073709552000","f64_bits":"3fd5555555555555","sat_casts":"2147483647 0 0","sign_ext":"-1 -32768","mem_1mib":"9de03dc5 c0c0c0c0c0b1600","hashmap":"1000 332833500","string":"héllo ✓ €€€"};
  var EXPECTED_BENCH = '64dbe4af8078d804';
  var EXPECTED_I64_CHECKSUM = 411441101;
  var out = document.createElement('pre');
  out.style.cssText = 'color:#dfe;background:#000;font:20px/1.4 monospace;margin:40px;white-space:pre-wrap';
  document.body.appendChild(out);
  var t0 = performance.now();
  var report = { schema: 'selftest-1', ua: navigator.userAgent, stages: {}, checks: {}, pass: 0, fail: 0 };
  function line(m) { out.textContent += m + '\n'; console.log('[selftest] ' + m); }
  function stage(name) { report.stages[name] = Math.round(performance.now() - t0); line('stage ' + name + ' +' + report.stages[name] + ' ms'); }
  function post() {
    var x = new XMLHttpRequest();
    x.open('POST', BASE + 'report');
    x.setRequestHeader('Content-Type', 'application/json');
    x.send(JSON.stringify(report));
  }
  stage('script');
  fetch(BASE + 'pkg/tizen_selftest_bg.wasm').then(function (r) { return r.arrayBuffer(); }).then(function (buf) {
    report.wasmBytes = buf.byteLength;
    stage('fetched');
    return WebAssembly.compile(buf);
  }).then(function (mod) {
    stage('compiled');
    return wasm_bindgen({ module_or_path: mod });
  }).then(function (exports) {
    stage('instantiated');
    // 1. i64 arithmetic with no strings involved.
    var ck = wasm_bindgen.i64_checksum() >>> 0;
    report.checks.i64_checksum_no_fmt = { got: ck, want: EXPECTED_I64_CHECKSUM, ok: ck === EXPECTED_I64_CHECKSUM };
    // 2. Memory growth: does the engine detach the old ArrayBuffer, or keep
    //    it alive with stale contents (what wasm-bindgen's cache assumed)?
    var mem = exports && exports.memory;
    if (mem) {
      var oldBuf = mem.buffer, oldView = new Uint8Array(oldBuf), oldLen = oldBuf.byteLength;
      var p = wasm_bindgen.alloc_pattern(8 * 1024 * 1024) >>> 0;
      var nb = mem.buffer, fresh = new Uint8Array(nb), patternOk = true;
      for (var i = 0; i < 8 * 1024 * 1024; i += 4099) { if (fresh[p + i] !== i % 251) { patternOk = false; break; } }
      report.memoryGrowth = {
        grew: nb.byteLength > oldLen, oldBytes: oldLen, newBytes: nb.byteLength,
        sameBufferObject: nb === oldBuf, oldViewByteLength: oldView.byteLength,
        freshViewSeesWrites: patternOk
      };
      line('memory growth: ' + JSON.stringify(report.memoryGrowth));
      report.checks.memory_growth_fresh_view = { got: patternOk, ok: patternOk };
    }
    var c = wasm_bindgen.constant();
    report.checks.constant = { got: c, ok: c === 'constant-ok' };
    var e = wasm_bindgen.echo('Žluťoučký kůň ✓');
    report.checks.echo = { got: e, ok: e === '<Žluťoučký kůň ✓|15>' };
    var got;
    try { got = JSON.parse(wasm_bindgen.selftest()); } catch (x) { got = { _error: String(x) }; }
    stage('selftest');
    Object.keys(EXPECTED).forEach(function (k) {
      report.checks[k] = { got: got[k], want: EXPECTED[k], ok: got[k] === EXPECTED[k] };
    });
    var b0 = performance.now();
    var bench = wasm_bindgen.bench_u64(10000000);
    report.benchU64Ms = Math.round(performance.now() - b0);
    report.checks.bench_u64 = { got: bench, want: EXPECTED_BENCH, ok: bench === EXPECTED_BENCH };
    var j0 = performance.now(), x = 0;
    for (var i = 0; i < 10000000; i++) { x = (x + i * 31) | 0; }
    report.benchJsI32Ms = Math.round(performance.now() - j0);
    Object.keys(report.checks).forEach(function (k) {
      var c = report.checks[k];
      if (c.ok) { report.pass++; } else { report.fail++; }
      line((c.ok ? 'ok   ' : 'FAIL ') + k + ': ' + JSON.stringify(c.got) + (c.ok ? '' : '  want ' + JSON.stringify(c.want)));
    });
    line('bench u64 10M: ' + report.benchU64Ms + ' ms (JS i32 loop ' + report.benchJsI32Ms + ' ms)');
    line(report.pass + ' pass, ' + report.fail + ' fail');
    post();
  }).catch(function (err) {
    report.error = String(err && err.stack ? err.stack : err);
    line('ERROR ' + report.error);
    post();
  });
})(typeof window !== 'undefined' ? window : this);
