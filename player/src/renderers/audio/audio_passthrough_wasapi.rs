//! Windows passthrough: E-AC-3 (Dolby Atmos included) / AC-3 to an HDMI
//! receiver as IEC 61937 bursts, on an exclusive-mode WASAPI stream.
//!
//! Shared mode cannot carry a bitstream (Windows mixes and resamples it), so
//! while this sink exists the normal PCM stream is closed ([`SharedOutputHold`])
//! and no other application is heard on the device. A device that does not take
//! the format refuses it at open; the player then decodes to PCM as usual.
//!
//! One render thread owns every COM object. It pulls whole bursts from the
//! queue `write` fills; while paused or out of data it keeps the link running
//! on zeros, between bursts only (a truncated burst makes receivers drop the
//! lock). Zeros are not content: the presented position is mapped back through
//! [`Played`], so the clock stands while they play.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject,
};

use super::bitstream::{link_rate, pack_burst, BitstreamCodec, BitstreamFormat, SAMPLES_PER_AU};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const MASK_STEREO: u32 = 0x3;
/// FL FR FC LFE SL SR (KSAUDIO_SPEAKER_5POINT1_SURROUND).
const MASK_5POINT1: u32 = 0x60F;
/// KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL / _PLUS / _PLUS_ATMOS.
const SUBTYPE_AC3: GUID = GUID::from_u128(0x00000092_0000_0010_8000_00aa00389b71);
const SUBTYPE_EAC3: GUID = GUID::from_u128(0x0000000a_0cea_0010_8000_00aa00389b71);
const SUBTYPE_EAC3_ATMOS: GUID = GUID::from_u128(0x0000010a_0cea_0010_8000_00aa00389b71);
/// Bytes per link frame: 16-bit stereo.
const FRAME_BYTES: usize = 4;
/// Access units queued before `write` blocks (~3.2 s, the depth the Android
/// track has; the feed buffers 3 s while paused before the start).
const QUEUE_AUS: usize = 100;
/// Endpoint buffer asked for (100 ns units): 20 ms, at least a device period.
const BUFFER_HNS: i64 = 200_000;
/// No buffer event for this long = the device is gone.
const DEAD_MS: u64 = 1_000;

/// `WAVEFORMATEXTENSIBLE_IEC61937` (not in the `windows` crate's Audio module).
#[repr(C, packed(1))]
#[derive(Clone, Copy)]
struct WaveFormatIec61937 {
    ext: WAVEFORMATEXTENSIBLE,
    encoded_samples_per_sec: u32,
    encoded_channel_count: u32,
    average_bytes_per_sec: u32,
}

/// How many bitstream sinks want the device, and whether the PCM thread has
/// let go of it.
pub(super) struct OutputHold {
    holders: AtomicUsize,
    closed: AtomicBool,
}

impl OutputHold {
    pub(super) fn new() -> Self {
        // Closed until the PCM thread opens a stream (it never does without a
        // device).
        Self { holders: AtomicUsize::new(0), closed: AtomicBool::new(true) }
    }

    /// PCM thread: whether it must stay off the device.
    pub(super) fn held(&self) -> bool {
        self.holders.load(Ordering::SeqCst) > 0
    }

    /// PCM thread, its stream closed: say so.
    pub(super) fn set_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// PCM thread, about to open a stream: `false` when it must not after all.
    /// Marked open first, so an `acquire` racing with this waits for it.
    pub(super) fn may_open(&self) -> bool {
        self.closed.store(false, Ordering::SeqCst);
        !self.held()
    }

    /// Ask for the device and wait (bounded) until the PCM stream is closed.
    pub(super) fn acquire(self: &Arc<Self>) -> SharedOutputHold {
        self.holders.fetch_add(1, Ordering::SeqCst);
        let start = Instant::now();
        while !self.closed.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
        SharedOutputHold(Arc::clone(self))
    }
}

/// Keeps the renderer's shared-mode stream closed while it exists.
pub(super) struct SharedOutputHold(Arc<OutputHold>);

impl Drop for SharedOutputHold {
    fn drop(&mut self) {
        self.0.holders.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Where the content sits among everything the device was handed.
#[derive(Default)]
struct Played {
    /// Link frames handed to the device, zeros included.
    device_frames: u64,
    /// Of those, content.
    content_frames: u64,
    /// (device start, content start, length) of recent content runs.
    runs: VecDeque<(u64, u64, u64)>,
}

impl Played {
    fn silence(&mut self, frames: u64) {
        self.device_frames += frames;
    }

    fn content(&mut self, frames: u64) {
        match self.runs.back_mut() {
            Some((start, _, len)) if *start + *len == self.device_frames => *len += frames,
            _ => self.runs.push_back((self.device_frames, self.content_frames, frames)),
        }
        self.device_frames += frames;
        self.content_frames += frames;
    }

    /// Content frames heard once the device has played `position` frames.
    fn at(&mut self, position: u64) -> u64 {
        while self.runs.len() > 1 && self.runs[1].0 <= position {
            self.runs.pop_front();
        }
        match self.runs.front() {
            Some(&(start, content, len)) => content + position.saturating_sub(start).min(len),
            None => 0,
        }
    }
}

struct Shared {
    /// Packed bursts waiting for the device.
    queue: Mutex<VecDeque<Vec<u8>>>,
    space: Condvar,
    paused: AtomicBool,
    started: AtomicBool,
    stop: AtomicBool,
    /// The stream ended by itself (device lost): nothing is consumed any more,
    /// which is what the audio watchdog rebuilds the pipeline on.
    dead: AtomicBool,
    /// Link frames of content handed to / presented by the device.
    consumed: AtomicU64,
    played: AtomicU64,
    aus_written: AtomicU64,
    bytes_written: AtomicU64,
}

pub(super) struct WasapiBitstreamSink {
    shared: Arc<Shared>,
    format: BitstreamFormat,
    device: String,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Released after the thread closed the exclusive stream (see Drop).
    hold: Option<SharedOutputHold>,
}

impl WasapiBitstreamSink {
    /// Open the default device for `format`, or `None` (decode to PCM then).
    pub(super) fn open(format: BitstreamFormat, hold: SharedOutputHold) -> Option<Self> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            space: Condvar::new(),
            paused: AtomicBool::new(false),
            started: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            consumed: AtomicU64::new(0),
            played: AtomicU64::new(0),
            aus_written: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
        });
        let (tx, rx) = mpsc::channel();
        let for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("bz-bitstream-out".into())
            .spawn(move || {
                // SAFETY: COM is initialised on this thread for as long as the stream lives (it is
                // dropped inside the match, before CoUninitialize) and the stream never leaves it.
                unsafe {
                    let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    match Stream::open(&format) {
                        Ok(stream) => {
                            let _ = tx.send(Ok(stream.device_name.clone()));
                            if let Err(e) = stream.pump(&for_thread) {
                                log::warn!("[audio-pt] WASAPI bitstream stream dead ({e})");
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string()));
                        }
                    }
                    for_thread.dead.store(true, Ordering::Release);
                    if com {
                        CoUninitialize();
                    }
                }
            })
            .ok()?;
        let opened = rx.recv().unwrap_or_else(|_| Err("render thread ended".into()));
        match opened {
            Ok(device) => {
                log::info!(
                    "[audio-pt] WASAPI passthrough on \"{device}\": {} {} Hz {} ch",
                    format.codec.label(),
                    format.sample_rate,
                    format.channels
                );
                Some(Self { shared, format, device, thread: Some(thread), hold: Some(hold) })
            }
            Err(why) => {
                log::info!("[audio-pt] no {} passthrough on the default device ({why})", format.codec.label());
                let _ = thread.join();
                None
            }
        }
    }

    fn ms(&self, link_frames: u64) -> u64 {
        link_frames * 1000 / link_rate(&self.format).max(1) as u64
    }
}

impl Drop for WasapiBitstreamSink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.hold.take();
    }
}

impl crate::renderers::AudioPassthrough for WasapiBitstreamSink {
    fn write(&self, au: &[u8], abort: &AtomicBool) {
        let Some(burst) = pack_burst(self.format.codec, au) else {
            log::warn!(
                "[audio-pt] access unit of {} bytes is not a {} frame",
                au.len(),
                self.format.codec.label()
            );
            return;
        };
        let mut queue = self.shared.queue.lock().unwrap();
        // A dead stream takes nothing: wait for the rebuild instead of racing
        // through the rest of the title.
        while queue.len() >= QUEUE_AUS || self.shared.dead.load(Ordering::Acquire) {
            if abort.load(Ordering::Relaxed) {
                return;
            }
            queue = self.shared.space.wait_timeout(queue, Duration::from_millis(20)).unwrap().0;
        }
        queue.push_back(burst);
        drop(queue);
        self.shared.aus_written.fetch_add(1, Ordering::Relaxed);
        self.shared.bytes_written.fetch_add(au.len() as u64, Ordering::Relaxed);
        self.shared.started.store(true, Ordering::Release);
    }

    fn played_ms(&self) -> Option<u64> {
        self.shared
            .started
            .load(Ordering::Acquire)
            .then(|| self.ms(self.shared.played.load(Ordering::Acquire)))
    }

    fn consumed_ms(&self) -> Option<u64> {
        self.shared
            .started
            .load(Ordering::Acquire)
            .then(|| self.ms(self.shared.consumed.load(Ordering::Acquire)))
    }

    fn flush(&self) {
        self.shared.queue.lock().unwrap().clear();
        self.shared.space.notify_all();
    }

    fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
    }

    fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    fn debug_output(&self) -> String {
        let s = &self.shared;
        let written_ms = s.aus_written.load(Ordering::Relaxed) * SAMPLES_PER_AU as u64 * 1000
            / self.format.sample_rate.max(1) as u64;
        format!(
            "WASAPI exclusive \"{}\" {} {} Hz {} ch  written {:.1}s ({:.1} MiB)  played {:.1}s{}{}",
            self.device,
            self.format.codec.label(),
            self.format.sample_rate,
            self.format.channels,
            written_ms as f64 / 1000.0,
            s.bytes_written.load(Ordering::Relaxed) as f64 / 1_048_576.0,
            self.ms(s.played.load(Ordering::Relaxed)) as f64 / 1000.0,
            if s.paused.load(Ordering::Relaxed) { "  paused" } else { "" },
            if s.dead.load(Ordering::Relaxed) { "  DEAD" } else { "" },
        )
    }
}

/// The formats to offer, best first. The Atmos subtype is newer and not every
/// driver lists it; plain DD+ carries the same bytes. Some drivers only know
/// the short form without the encoded-stream fields.
fn candidates(format: &BitstreamFormat) -> Vec<WaveFormatIec61937> {
    let subtypes: &[GUID] = match format.codec {
        BitstreamCodec::Ac3 => &[SUBTYPE_AC3],
        BitstreamCodec::Eac3 { atmos: true } => &[SUBTYPE_EAC3_ATMOS, SUBTYPE_EAC3],
        BitstreamCodec::Eac3 { atmos: false } => &[SUBTYPE_EAC3],
    };
    let rate = link_rate(format);
    let mut out = Vec::new();
    for &subtype in subtypes {
        for long in [true, false] {
            let mut ext = WAVEFORMATEXTENSIBLE::default();
            ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
            ext.Format.nChannels = 2;
            ext.Format.nSamplesPerSec = rate;
            ext.Format.wBitsPerSample = 16;
            ext.Format.nBlockAlign = FRAME_BYTES as u16;
            ext.Format.nAvgBytesPerSec = rate * FRAME_BYTES as u32;
            ext.Format.cbSize = if long { 34 } else { 22 };
            ext.Samples.wValidBitsPerSample = 16;
            ext.dwChannelMask = if long && format.channels > 2 { MASK_5POINT1 } else { MASK_STEREO };
            ext.SubFormat = subtype;
            out.push(WaveFormatIec61937 {
                ext,
                encoded_samples_per_sec: format.sample_rate,
                encoded_channel_count: format.channels as u32,
                average_bytes_per_sec: 0,
            });
        }
    }
    out
}

struct Stream {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    clock_hz: u64,
    event: HANDLE,
    buffer_frames: u32,
    rate: u32,
    device_name: String,
}

impl Stream {
    /// # Safety
    /// COM must be initialised on the calling thread; the stream must be used and dropped there.
    unsafe fn open(format: &BitstreamFormat) -> windows::core::Result<Self> {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let device_name = friendly_name(&dev);
        let mut client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let mut refused = HRESULT(0);
        let wave = candidates(format)
            .into_iter()
            .find(|f| {
                refused = client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, wave_ptr(f), None);
                refused == HRESULT(0)
            })
            .ok_or_else(|| {
                let code = if refused.is_err() { refused } else { AUDCLNT_E_UNSUPPORTED_FORMAT };
                windows::core::Error::from_hresult(code)
            })?;

        let mut default_period = 0i64;
        client.GetDevicePeriod(Some(&mut default_period), None)?;
        let rate = link_rate(format);
        let init = |client: &IAudioClient, hns: i64| {
            client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                hns,
                hns,
                wave_ptr(&wave),
                None,
            )
        };
        let mut result = init(&client, BUFFER_HNS.max(default_period));
        if result.as_ref().is_err_and(|e| e.code() == AUDCLNT_E_INVALID_DEVICE_PERIOD) {
            client = dev.Activate(CLSCTX_ALL, None)?;
            result = init(&client, default_period);
        }
        if result.as_ref().is_err_and(|e| e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED) {
            // The documented way: take the aligned size and start over.
            let frames = client.GetBufferSize()? as i64;
            client = dev.Activate(CLSCTX_ALL, None)?;
            result = init(&client, (frames * 10_000_000 + rate as i64 / 2) / rate as i64);
        }
        result?;

        let render: IAudioRenderClient = client.GetService()?;
        let clock: IAudioClock = client.GetService()?;
        let clock_hz = clock.GetFrequency()?.max(1);
        let buffer_frames = client.GetBufferSize()?;
        let event = CreateEventW(None, false, false, None)?;
        // Owns the event from here on, so an error below closes it.
        let stream = Self { client, render, clock, clock_hz, event, buffer_frames, rate, device_name };
        stream.client.SetEventHandle(event)?;
        Ok(stream)
    }

    /// Feed the device until the sink is dropped (Ok) or it fails (Err).
    ///
    /// # Safety
    /// On the thread that opened `self`, COM still initialised.
    unsafe fn pump(&self, shared: &Shared) -> windows::core::Result<()> {
        let mut task = 0u32;
        let mmcss = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task);
        let result = self.feed(shared);
        if let Ok(handle) = mmcss {
            let _ = AvRevertMmThreadCharacteristics(handle);
        }
        let _ = self.client.Stop();
        result
    }

    /// # Safety
    /// As `pump`.
    unsafe fn feed(&self, shared: &Shared) -> windows::core::Result<()> {
        let mut played = Played::default();
        let mut burst = Burst::default();
        // Exclusive event mode: the first buffer goes in before Start, then
        // one whole buffer per event.
        self.fill(shared, &mut played, &mut burst)?;
        self.client.Start()?;
        let mut last_event = Instant::now();
        while !shared.stop.load(Ordering::Acquire) {
            if WaitForSingleObject(self.event, 100) != WAIT_OBJECT_0 {
                if last_event.elapsed() > Duration::from_millis(DEAD_MS) {
                    return Err(windows::core::Error::new(
                        AUDCLNT_E_DEVICE_INVALIDATED,
                        format!("no buffer event for {DEAD_MS} ms"),
                    ));
                }
                continue;
            }
            last_event = Instant::now();
            self.fill(shared, &mut played, &mut burst)?;
            let mut position = 0u64;
            self.clock.GetPosition(&mut position, None)?;
            let frames = (position as u128 * self.rate as u128 / self.clock_hz as u128) as u64;
            shared.played.fetch_max(played.at(frames), Ordering::AcqRel);
        }
        Ok(())
    }

    /// # Safety
    /// As `pump`.
    unsafe fn fill(&self, shared: &Shared, played: &mut Played, burst: &mut Burst) -> windows::core::Result<()> {
        let ptr = self.render.GetBuffer(self.buffer_frames)?;
        let mut out = std::slice::from_raw_parts_mut(ptr, self.buffer_frames as usize * FRAME_BYTES);
        while !out.is_empty() {
            if burst.left().is_empty() && !shared.paused.load(Ordering::Acquire) {
                let next = shared.queue.lock().unwrap().pop_front();
                if let Some(data) = next {
                    *burst = Burst { data, at: 0 };
                    shared.space.notify_all();
                }
            }
            let n = burst.left().len().min(out.len());
            if n == 0 {
                out.fill(0);
                played.silence((out.len() / FRAME_BYTES) as u64);
                break;
            }
            out[..n].copy_from_slice(&burst.left()[..n]);
            burst.at += n;
            played.content((n / FRAME_BYTES) as u64);
            out = &mut out[n..];
        }
        self.render.ReleaseBuffer(self.buffer_frames, 0)?;
        shared.consumed.store(played.content_frames, Ordering::Release);
        Ok(())
    }
}

/// The burst being copied to the device, and how far.
#[derive(Default)]
struct Burst {
    data: Vec<u8>,
    at: usize,
}

impl Burst {
    fn left(&self) -> &[u8] {
        &self.data[self.at..]
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: the event was created in `open` and is closed only here.
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

fn wave_ptr(f: &WaveFormatIec61937) -> *const WAVEFORMATEX {
    (f as *const WaveFormatIec61937).cast()
}

/// # Safety
/// COM must be initialised on the calling thread.
unsafe fn friendly_name(dev: &IMMDevice) -> String {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    dev.OpenPropertyStore(STGM_READ)
        .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
        .map(|v| v.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wave_format_is_laid_out_as_windows_expects() {
        assert_eq!(std::mem::size_of::<WAVEFORMATEX>(), 18);
        assert_eq!(std::mem::size_of::<WaveFormatIec61937>(), 18 + 34);
    }

    #[test]
    fn silence_does_not_move_the_content_clock() {
        let mut p = Played::default();
        p.silence(1_000);
        assert_eq!(p.at(500), 0);
        p.content(600);
        p.content(400);
        assert_eq!(p.at(1_000), 0);
        assert_eq!(p.at(1_500), 500);
        p.silence(5_000); // pause
        p.content(1_000);
        assert_eq!(p.at(2_000), 1_000);
        assert_eq!(p.at(6_000), 1_000, "stands during the pause");
        assert_eq!(p.at(7_000), 1_000);
        assert_eq!(p.at(7_250), 1_250);
        assert_eq!(p.at(99_000), 2_000, "never past what was handed over");
    }

    #[test]
    fn the_pcm_thread_gives_way_and_comes_back() {
        let hold = Arc::new(OutputHold::new());
        assert!(hold.may_open());
        let pcm = {
            let hold = Arc::clone(&hold);
            std::thread::spawn(move || {
                while !hold.held() {
                    std::thread::yield_now();
                }
                hold.set_closed();
            })
        };
        let first = hold.acquire();
        pcm.join().unwrap();
        assert!(!hold.may_open());
        hold.set_closed();
        let second = hold.acquire();
        drop(first);
        assert!(hold.held(), "the newer sink still needs the device");
        drop(second);
        assert!(hold.may_open());
    }

    /// Needs a device: prints whether the default one takes each format, and
    /// plays two seconds of silence where it does.
    /// `cargo test -p player --lib passthrough_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn passthrough_probe() {
        use crate::renderers::AudioPassthrough;
        let _ = env_logger::builder().is_test(false).filter_level(log::LevelFilter::Info).try_init();
        let codecs = [
            BitstreamCodec::Ac3,
            BitstreamCodec::Eac3 { atmos: false },
            BitstreamCodec::Eac3 { atmos: true },
        ];
        for codec in codecs {
            let format = BitstreamFormat { codec, sample_rate: 48_000, channels: 6 };
            let hold = Arc::new(OutputHold::new()).acquire();
            let Some(sink) = WasapiBitstreamSink::open(format, hold) else {
                continue;
            };
            let abort = AtomicBool::new(false);
            let au = super::super::bitstream::silent_au(&format).unwrap();
            for _ in 0..62 {
                sink.write(au, &abort);
            }
            std::thread::sleep(Duration::from_millis(2_500));
            println!("{}", sink.debug_output());
            assert_eq!(sink.played_ms(), Some(62 * 32));
        }
    }
}
