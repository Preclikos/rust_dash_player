// Validate that a .wasm uses ONLY the WebAssembly MVP (what Chromium 56-63,
// i.e. Samsung Tizen 4/5 TVs, can compile): no sign-ext, non-trapping
// float-to-int, bulk memory, reference types, multi-value, SIMD, threads or
// mutable-global import/export. Decodes every instruction of every function
// body, so a single stray post-MVP opcode is found.
//
//   node check-wasm-mvp.mjs path/to/module.wasm
//
// Exit 0 = MVP only; 1 = violations (listed, first 20 per kind).
import { readFileSync } from 'node:fs';

const file = process.argv[2];
if (!file) {
  console.error('usage: node check-wasm-mvp.mjs module.wasm');
  process.exit(2);
}
const b = readFileSync(file);
let p = 0;
const problems = new Map();
function problem(kind, where) {
  const list = problems.get(kind) || [];
  if (list.length < 20) list.push(where);
  problems.set(kind, list);
  problems.set(kind + '#', (problems.get(kind + '#') || 0) + 1);
}
function u32() {
  let r = 0, s = 0, x;
  do { x = b[p++]; r += (x & 0x7f) * 2 ** s; s += 7; } while (x & 0x80);
  return r;
}
function sleb() { let x; do { x = b[p++]; } while (x & 0x80); }
const VALTYPES = new Set([0x7f, 0x7e, 0x7d, 0x7c]);
function valtype(where) {
  const t = b[p++];
  if (!VALTYPES.has(t)) problem(t === 0x7b ? 'simd v128 type' : 'reference/unknown value type 0x' + t.toString(16), where);
}
function limits() { const f = b[p++]; u32(); if (f & 1) u32(); if (f & ~1) problem('memory/table limits flags 0x' + f.toString(16) + ' (shared/memory64)', 'limits'); }
function constExpr(where) {
  // MVP: one of i32/i64/f32/f64.const or global.get, then end
  const op = b[p++];
  if (op === 0x41 || op === 0x42) sleb();
  else if (op === 0x43) p += 4;
  else if (op === 0x44) p += 8;
  else if (op === 0x23) u32();
  else problem('non-MVP constant expression op 0x' + op.toString(16), where);
  if (b[p++] !== 0x0b) problem('extended constant expression', where);
}

if (b.readUInt32LE(0) !== 0x6d736100) throw new Error('not a wasm module');
p = 8;
let funcBodies = 0, instructions = 0;
const globalMut = []; // index space: imported globals first
while (p < b.length) {
  const id = b[p++];
  const len = u32();
  const start = p, end = p + len;
  switch (id) {
    case 0: break; // custom
    case 1: { // types
      const n = u32();
      for (let i = 0; i < n; i++) {
        if (b[p++] !== 0x60) problem('non-func type', 'type ' + i);
        const np = u32(); for (let k = 0; k < np; k++) valtype('type ' + i + ' param');
        const nr = u32(); if (nr > 1) problem('multi-value result', 'type ' + i);
        for (let k = 0; k < nr; k++) valtype('type ' + i + ' result');
      }
      break;
    }
    case 2: { // imports
      const n = u32();
      for (let i = 0; i < n; i++) {
        const ml = u32(); const mod = b.slice(p, p + ml).toString(); p += ml;
        const fl = u32(); const name = b.slice(p, p + fl).toString(); p += fl;
        const kind = b[p++];
        if (kind === 0) u32();
        else if (kind === 1) { if (b[p++] !== 0x70) problem('table of non-funcref', mod + '.' + name); limits(); }
        else if (kind === 2) limits();
        else if (kind === 3) { valtype(mod + '.' + name); const m = b[p++]; globalMut.push(m); if (m) problem('mutable-global import', mod + '.' + name); }
        else problem('import kind ' + kind, mod + '.' + name);
      }
      break;
    }
    case 4: { const n = u32(); if (n > 1) problem('multiple tables', 'table section'); for (let i = 0; i < n; i++) { if (b[p++] !== 0x70) problem('table of non-funcref', 'table ' + i); limits(); } break; }
    case 5: { const n = u32(); if (n > 1) problem('multiple memories', 'memory section'); for (let i = 0; i < n; i++) limits(); break; }
    case 6: { const n = u32(); for (let i = 0; i < n; i++) { valtype('global ' + i); globalMut.push(b[p++]); constExpr('global ' + i); } break; }
    case 7: { // exports
      const n = u32();
      for (let i = 0; i < n; i++) {
        const l = u32(); const name = b.slice(p, p + l).toString(); p += l; const k = b[p++]; const idx = u32();
        if (k === 3 && globalMut[idx] !== 0) problem('mutable-global export', name);
      }
      break;
    }
    case 9: { // elements
      const n = u32();
      for (let i = 0; i < n; i++) {
        const flags = u32();
        if (flags !== 0) { problem('element segment flags ' + flags + ' (bulk memory / reference types)', 'elem ' + i); p = end; break; }
        constExpr('elem ' + i);
        const m = u32(); for (let k = 0; k < m; k++) u32();
      }
      break;
    }
    case 10: { // code
      const n = u32();
      for (let f = 0; f < n; f++) {
        const size = u32();
        const bodyEnd = p + size;
        const nl = u32();
        for (let k = 0; k < nl; k++) { u32(); valtype('func ' + f + ' local'); }
        while (p < bodyEnd) {
          const at = p;
          const op = b[p++];
          instructions++;
          const where = 'func ' + f + ' @0x' + at.toString(16);
          if (op <= 0x01 || op === 0x05 || op === 0x0b || op === 0x0f || op === 0x1a || op === 0x1b) continue;
          if (op >= 0x02 && op <= 0x04) {
            const bt = b[p];
            if (bt === 0x40 || VALTYPES.has(bt)) p++;
            else { problem('multi-value block type', where); sleb(); }
            continue;
          }
          if (op === 0x0c || op === 0x0d || op === 0x10) { u32(); continue; }
          if (op === 0x0e) { const c = u32(); for (let k = 0; k <= c; k++) u32(); continue; }
          if (op === 0x11) { u32(); if (b[p] !== 0x00) problem('call_indirect table index not the MVP 0x00 byte', where); u32(); continue; }
          if (op >= 0x20 && op <= 0x24) { u32(); continue; }
          if (op >= 0x28 && op <= 0x3e) { u32(); u32(); continue; }
          if (op === 0x3f || op === 0x40) { if (b[p] !== 0x00) problem('memory index not 0x00', where); p++; continue; }
          if (op === 0x41 || op === 0x42) { sleb(); continue; }
          if (op === 0x43) { p += 4; continue; }
          if (op === 0x44) { p += 8; continue; }
          if (op >= 0x45 && op <= 0xbf) continue;
          if (op >= 0xc0 && op <= 0xc4) { problem('sign-ext', where); continue; }
          if (op === 0x1c) { problem('typed select (reference types)', where); const c = u32(); p += c; continue; }
          if (op === 0x25 || op === 0x26 || (op >= 0xd0 && op <= 0xd2)) { problem('reference types op 0x' + op.toString(16), where); p = bodyEnd; break; }
          if (op === 0xfc) {
            const sub = u32();
            problem(sub <= 7 ? 'non-trapping float-to-int (0xfc ' + sub + ')' : 'bulk memory / table op (0xfc ' + sub + ')', where);
            p = bodyEnd; break; // immediates vary; skip the rest of this body
          }
          if (op === 0xfd) { problem('SIMD', where); p = bodyEnd; break; }
          if (op === 0xfe) { problem('threads/atomics', where); p = bodyEnd; break; }
          problem('unknown opcode 0x' + op.toString(16), where);
          p = bodyEnd;
          break;
        }
        p = bodyEnd;
        funcBodies++;
      }
      break;
    }
    case 11: { // data
      const n = u32();
      for (let i = 0; i < n; i++) {
        const flags = u32();
        if (flags !== 0) { problem('passive/indexed data segment (bulk memory)', 'data ' + i); p = end; break; }
        constExpr('data ' + i);
        const l = u32(); p += l;
      }
      break;
    }
    case 12: problem('data count section (bulk memory)', 'section 12'); break;
    case 13: problem('tag section (exception handling)', 'section 13'); break;
    default: break;
  }
  p = end;
}

const kinds = [...problems.keys()].filter((k) => !k.endsWith('#'));
console.log(`${file}: ${funcBodies} functions, ${instructions} instructions decoded`);
if (!kinds.length) {
  console.log('MVP only: OK');
  process.exit(0);
}
for (const k of kinds) console.log(`  ${k}: ${problems.get(k + '#')}x  e.g. ${problems.get(k).slice(0, 3).join('; ')}`);
process.exit(1);
