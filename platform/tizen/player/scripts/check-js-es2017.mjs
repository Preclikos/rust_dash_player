// Rewrite and check the wasm-bindgen glue for Chromium 56-63 (ES2017).
//
//   node check-js-es2017.mjs file.js [--fix]
//
// --fix rewrites the post-ES2017 constructs wasm-bindgen is known to emit
// (optional chaining on a regex match) and fails on anything it cannot.
// The check is lexical: it strips strings, template literals, comments and
// regex literals, then looks for `?.`, `??`, `||=`, `&&=`, numeric
// separators, class fields / private names and `BigInt` usage outside a
// typeof guard.
import { readFileSync, writeFileSync } from 'node:fs';

const [file, flag] = process.argv.slice(2);
let src = readFileSync(file, 'utf8');

if (flag === '--fix') {
  // const className = /\[object ([^\]]+)\]/.exec(toStringOutput)?.[1];
  src = src.replace(/(\/\\\[object \(\[\^\\\]\]\+\)\\\]\/\.exec\(([A-Za-z_$][\w$]*)\))\?\.\[1\]/g, '($1 || [])[1]');
  // wasm-bindgen refreshes its cached typed-array views of wasm memory only
  // when the cached one reads byteLength 0, i.e. it assumes memory.grow
  // detaches the old ArrayBuffer. Chromium 63 on 32-bit ARM (Samsung 2019
  // TVs) keeps the old buffer alive with its old contents, so every string
  // read after the first growth came from a stale copy. Compare identity.
  src = src.replace(/(cached\w+Memory0)\.byteLength === 0/g, '$1.buffer !== wasm.memory.buffer');
  writeFileSync(file, src);
}

// Lexical strip: replace strings/templates/comments/regex with spaces.
function strip(s) {
  let out = '';
  let i = 0;
  let prevSignificant = '';
  while (i < s.length) {
    const c = s[i], d = s[i + 1];
    if (c === '/' && d === '/') { while (i < s.length && s[i] !== '\n') i++; continue; }
    if (c === '/' && d === '*') {
      i += 2;
      while (i < s.length && !(s[i] === '*' && s[i + 1] === '/')) { if (s[i] === '\n') out += '\n'; i++; }
      i += 2; continue;
    }
    if (c === '"' || c === "'" || c === '`') {
      const q = c; i++;
      while (i < s.length && s[i] !== q) { if (s[i] === '\\') i++; else if (s[i] === '\n') out += '\n'; i++; }
      i++; out += ' "" '; prevSignificant = '"'; continue;
    }
    if (c === '/' && /[(,=:[!&|?{};+\-*%<>~^]|^$/.test(prevSignificant)) {
      // regex literal
      i++;
      let cls = false;
      while (i < s.length) {
        if (s[i] === '\\') { i += 2; continue; }
        if (s[i] === '[') cls = true; else if (s[i] === ']') cls = false;
        else if (s[i] === '/' && !cls) break;
        i++;
      }
      i++;
      while (/[a-z]/.test(s[i] || '')) i++;
      out += ' /r/ '; prevSignificant = '/'; continue;
    }
    out += c;
    if (!/\s/.test(c)) prevSignificant = c;
    i++;
  }
  return out;
}

if (/cached\w+Memory0\.byteLength === 0/.test(src)) {
  console.log(file + ': memory view cache still keyed on byteLength === 0 (run with --fix)');
  process.exit(1);
}
const code = strip(src);
const lines = code.split('\n');
const bad = [];
const checks = [
  [/\?\.(?!\d)/, 'optional chaining ?.'],
  [/\?\?/, 'nullish coalescing ??'],
  [/(\|\||&&)=/, 'logical assignment'],
  [/(?<![\w$])\d[\d_]*_\d/, 'numeric separator'],
  [/(?<![\w$])#[A-Za-z_$][\w$]*/, 'private name #x'],
  [/(?<![\w$.])\d+n\b/, 'BigInt literal'],
];
lines.forEach((l, n) => {
  for (const [re, what] of checks) if (re.test(l)) bad.push(`${file}:${n + 1}: ${what}: ${src.split('\n')[n].trim().slice(0, 120)}`);
  if (/\bBigInt\b/.test(l) && !/typeof BigInt/.test(l)) bad.push(`${file}:${n + 1}: BigInt (no BigInt before Chromium 67)`);
});
if (bad.length) {
  console.log(bad.join('\n'));
  process.exit(1);
}
console.log(`${file}: no post-ES2017 syntax found`);
