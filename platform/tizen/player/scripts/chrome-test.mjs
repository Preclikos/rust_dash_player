// Drive a page in a throwaway Chrome over the DevTools protocol and print
// its console plus the final report (window.RP_REPORT).
//
//   node chrome-test.mjs <page url> [--seconds 60] [--headful] [--chrome path]
//
// Exit 0 when a report arrived with no error, 1 otherwise.
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const args = process.argv.slice(2);
const url = args[0];
const opt = (name, dflt) => {
  const i = args.indexOf('--' + name);
  return i < 0 ? dflt : args[i + 1];
};
const seconds = +opt('seconds', 60);
const headful = args.includes('--headful');
const chrome = opt('chrome', 'C:/Program Files/Google/Chrome/Application/chrome.exe');
const port = 9333 + Math.floor(Math.random() * 500);
const profile = mkdtempSync(join(tmpdir(), 'rp-chrome-'));

const proc = spawn(chrome, [
  ...(headful ? [] : ['--headless=new']),
  `--remote-debugging-port=${port}`,
  `--user-data-dir=${profile}`,
  '--autoplay-policy=no-user-gesture-required',
  '--no-first-run', '--no-default-browser-check', '--mute-audio',
  '--window-size=1920,1080',
  'about:blank',
], { stdio: 'ignore' });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let ws;
for (let i = 0; i < 50 && !ws; i++) {
  await sleep(200);
  try {
    const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    const page = list.find((t) => t.type === 'page');
    if (page) ws = new WebSocket(page.webSocketDebuggerUrl);
  } catch {}
}
if (!ws) { console.error('Chrome did not come up'); proc.kill(); process.exit(2); }
await new Promise((r) => ws.addEventListener('open', r));

let id = 0;
const pending = new Map();
const send = (method, params = {}) =>
  new Promise((resolve) => { const i = ++id; pending.set(i, resolve); ws.send(JSON.stringify({ id: i, method, params })); });
let exceptions = 0;
ws.addEventListener('message', (m) => {
  const msg = JSON.parse(m.data);
  if (msg.id && pending.has(msg.id)) { pending.get(msg.id)(msg.result || msg.error); pending.delete(msg.id); return; }
  if (msg.method === 'Runtime.consoleAPICalled') {
    const text = msg.params.args.map((a) => (a.value !== undefined ? a.value : a.description || '')).join(' ');
    if (/"type":"(position|stats)"/.test(text)) return;
    console.log(`[${msg.params.type}] ${text}`);
  }
  if (msg.method === 'Runtime.exceptionThrown') {
    exceptions++;
    const d = msg.params.exceptionDetails;
    console.log('[exception] ' + ((d.exception && d.exception.description) || d.text));
  }
});
await send('Runtime.enable');
await send('Page.enable');
await send('Page.navigate', { url });

const started = Date.now();
let report = null;
while (Date.now() - started < seconds * 1000) {
  await sleep(1000);
  const r = await send('Runtime.evaluate', { expression: 'JSON.stringify(window.RP_REPORT || null)', returnByValue: true });
  if (r && r.result && r.result.value && r.result.value !== 'null') { report = JSON.parse(r.result.value); break; }
}
if (!report) {
  const r = await send('Runtime.evaluate', {
    expression: 'JSON.stringify(window.RP_DEMO_API ? window.RP_DEMO_API.report() : null)',
    returnByValue: true,
  });
  report = r && r.result && r.result.value ? JSON.parse(r.result.value) : null;
  console.log('(no scripted report within the time limit; snapshot taken)');
}
console.log('REPORT ' + JSON.stringify(report, null, 1));
ws.close();
proc.kill();
await sleep(500);
try { rmSync(profile, { recursive: true, force: true }); } catch {}
process.exit(!report || report.lastError || exceptions > 0 ? 1 : 0);
