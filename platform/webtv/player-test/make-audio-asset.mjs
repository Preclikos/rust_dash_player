// A small CLEAR DASH asset with four audio tracks a Tizen TV plays (AAC-LC
// 48 kHz stereo `en` and `fr`, E-AC-3 5.1 `cs`, AC-3 5.1 `de`) over a 720p/360p HEVC
// ladder, 60 s, with the conformance beep + white flash every even second.
// For the test app's audio-switch scenario: the public test stream has one
// audio track a TV can decode.
//
//   node make-audio-asset.mjs <out dir> [--hevc hevc_qsv|hevc_nvenc|libx265]
//
// ffmpeg only (no packager): single-file fragmented MP4 with a global sidx
// per representation, the production layout; the MPD's byte ranges are read
// back from the files. Unencrypted on purpose — ffmpeg's CENC output is
// broken with a global sidx (see scripts/conformance/make-asset.ps1, which
// makes the encrypted asset with shaka-packager).
import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const out = process.argv[2];
if (!out) { console.error('usage: node make-audio-asset.mjs <out dir> [--hevc encoder]'); process.exit(2); }
const hevcIdx = process.argv.indexOf('--hevc');
const hevc = hevcIdx > 0 ? process.argv[hevcIdx + 1] : 'hevc_qsv';
mkdirSync(out, { recursive: true });

const flash = "drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='lt(mod(t\\,2)\\,0.167)'";
const beep = "volume='if(lt(mod(t\\,2)\\,0.05),1,0)':eval=frame";
const frag = ['-movflags', 'frag_keyframe+empty_moov+default_base_moof+global_sidx', '-frag_duration', '2000000'];
const ff = (args) => execFileSync('ffmpeg', ['-y', '-v', 'error', ...args], { stdio: 'inherit' });

const hevcOpts = hevc === 'libx265'
  ? ['-c:v', 'libx265', '-x265-params', 'keyint=48:min-keyint=48:bframes=0:scenecut=0']
  : hevc === 'hevc_qsv'
    ? ['-c:v', 'hevc_qsv', '-g', '48', '-bf', '0', '-idr_interval', '0', '-strict_gop', '1']
    : ['-c:v', hevc, '-g', '48', '-bf', '0'];
const video = [
  { file: 'v720.mp4', w: 1280, h: 720, kbps: 3000 },
  { file: 'v360.mp4', w: 640, h: 360, kbps: 800 },
];
for (const v of video) {
  ff(['-f', 'lavfi', '-i', `testsrc2=duration=60:size=${v.w}x${v.h}:rate=24`, '-vf', flash,
    ...hevcOpts, '-b:v', `${v.kbps}k`, '-pix_fmt', 'nv12', '-tag:v', 'hvc1', ...frag, join(out, v.file)]);
}
const sine = ['-f', 'lavfi', '-i', 'sine=frequency=1000:sample_rate=48000:duration=60'];
const to51 = `${beep},pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0`;
const audio = [
  { file: 'aac_en.mp4', lang: 'en', codecs: 'mp4a.40.2', ch: 2, kbps: 128, args: ['-af', beep, '-c:a', 'aac', '-b:a', '128k', '-ac', '2'] },
  { file: 'eac3_cs.mp4', lang: 'cs', codecs: 'ec-3', ch: 6, kbps: 384, args: ['-af', to51, '-c:a', 'eac3', '-b:a', '384k'] },
  { file: 'ac3_de.mp4', lang: 'de', codecs: 'ac-3', ch: 6, kbps: 384, args: ['-af', to51, '-c:a', 'ac3', '-b:a', '384k'] },
  // A second AAC track (440 Hz beep): a switch a desktop browser can play too.
  { file: 'aac_fr.mp4', lang: 'fr', codecs: 'mp4a.40.2', ch: 2, kbps: 128, src: 440, args: ['-af', beep, '-c:a', 'aac', '-b:a', '128k', '-ac', '2'] },
];
// (E-)AC-3 cannot write an empty moov before its first packet: delay_moov.
const fragAudio = ['-movflags', 'frag_keyframe+delay_moov+default_base_moof+global_sidx', '-frag_duration', '2000000'];
for (const a of audio) {
  const src = ['-f', 'lavfi', '-i', `sine=frequency=${a.src || 1000}:sample_rate=48000:duration=60`];
  ff([...src, ...a.args, ...fragAudio, join(out, a.file)]);
}

// Add `secs` to every tfdt and to the sidx earliest_presentation_time, in
// the track's timescale (from mdhd), in place.
function shiftTimes(file, secs) {
  const b = readFileSync(file);
  const find = (type, from) => b.indexOf(Buffer.from(type, 'latin1'), from);
  const mdhd = find('mdhd', 0);
  const ts = b[mdhd + 4] === 1 ? b.readUInt32BE(mdhd + 4 + 4 + 16) : b.readUInt32BE(mdhd + 4 + 4 + 8);
  const delta = BigInt(Math.round(secs * ts));
  const bump = (at, v1) => {
    if (v1) { b.writeBigUInt64BE(b.readBigUInt64BE(at) + delta, at); } else { b.writeUInt32BE(Number(BigInt(b.readUInt32BE(at)) + delta), at); }
  };
  const sidx = find('sidx', 0);
  if (sidx > 0) { bump(sidx + 4 + 4 + 8, b[sidx + 4] === 1); } // after version/flags, reference_ID, timescale
  let n = 0;
  for (let p = find('tfdt', 0); p > 0; p = find('tfdt', p + 4)) { bump(p + 8, b[p + 4] === 1); n++; }
  writeFileSync(file, b);
  console.log(`${file}: +${secs} s (${delta} ticks at ${ts}) on sidx and ${n} tfdt`);
}

// Byte ranges: init = ftyp+moov, index = the sidx.
function ranges(file) {
  const b = readFileSync(join(out, file));
  let p = 0, initEnd = 0, sidx = null;
  while (p + 8 <= b.length) {
    let size = b.readUInt32BE(p);
    const type = b.toString('latin1', p + 4, p + 8);
    if (size === 1) { size = Number(b.readBigUInt64BE(p + 8)); }
    if (type === 'moov') { initEnd = p + size; }
    if (type === 'sidx' && !sidx) { sidx = [p, p + size - 1]; }
    if (type === 'moof') { break; }
    p += size;
  }
  if (!initEnd || !sidx) { throw new Error(file + ': no moov/sidx'); }
  return { init: `0-${initEnd - 1}`, index: `${sidx[0]}-${sidx[1]}` };
}
function hevcCodec(file) {
  // hvcC: profile/tier/level from the decoder configuration record.
  const b = readFileSync(join(out, file));
  const i = b.indexOf('hvcC');
  const profile = b[i + 5] & 0x1f, tier = (b[i + 5] >> 5) & 1, level = b[i + 16];
  const compat = b.readUInt32BE(i + 6);
  let rev = 0;
  for (let k = 0; k < 32; k++) { if (compat & (1 << k)) { rev |= 1 << (31 - k); } }
  return `hvc1.${profile}.${(rev >>> 0).toString(16)}.${tier ? 'H' : 'L'}${level}.90`;
}

const rep = (id, attrs, file) => {
  const r = ranges(file);
  return `      <Representation id="${id}" ${attrs}>
        <BaseURL>${file}</BaseURL>
        <SegmentBase indexRange="${r.index}"><Initialization range="${r.init}"/></SegmentBase>
      </Representation>`;
};
let id = 0;
const mpd = `<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" type="static" minBufferTime="PT2S" mediaPresentationDuration="PT60S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4" frameRate="24" subsegmentAlignment="true">
${video.map((v) => rep(id++, `bandwidth="${v.kbps * 1000}" codecs="${hevcCodec(v.file)}" width="${v.w}" height="${v.h}" sar="1:1"`, v.file)).join('\n')}
    </AdaptationSet>
${audio.map((a, i) => `    <AdaptationSet id="${i + 1}" contentType="audio" mimeType="audio/mp4" lang="${a.lang}" subsegmentAlignment="true">
      <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="${a.ch}"/>
${rep(id++, `bandwidth="${a.kbps * 1000}" codecs="${a.codecs}" audioSamplingRate="48000"`, a.file)}
    </AdaptationSet>`).join('\n')}
  </Period>
</MPD>
`;
writeFileSync(join(out, 'manifest.mpd'), mpd);

// manifest-late.mpd: the same video with an AAC track whose timestamps start
// 1 s late (real content does this) — the player must jump the start gap.
// Shifted where real content has it: every fragment's decode time (tfdt)
// and the sidx's earliest presentation time move 1 s later. (ffmpeg's
// -output_ts_offset writes an empty edit instead, which players ignore.)
ff([...sine, '-af', beep, '-c:a', 'aac', '-b:a', '128k', '-ac', '2', ...fragAudio, join(out, 'aac_late.mp4')]);
shiftTimes(join(out, 'aac_late.mp4'), 1.0);
id = 0;
const late = `<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" type="static" minBufferTime="PT2S" mediaPresentationDuration="PT60S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4" frameRate="24" subsegmentAlignment="true">
${video.map((v) => rep(id++, `bandwidth="${v.kbps * 1000}" codecs="${hevcCodec(v.file)}" width="${v.w}" height="${v.h}" sar="1:1"`, v.file)).join('\n')}
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4" lang="en" subsegmentAlignment="true">
      <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="2"/>
${rep(id++, 'bandwidth="128000" codecs="mp4a.40.2" audioSamplingRate="48000"', 'aac_late.mp4')}
    </AdaptationSet>
  </Period>
</MPD>
`;
writeFileSync(join(out, 'manifest-late.mpd'), late);
console.log('wrote', join(out, 'manifest.mpd'));
