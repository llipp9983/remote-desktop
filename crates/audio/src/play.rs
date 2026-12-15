//! WASAPI playback on the default output device.
use crate::jitter::Jitter;
use crate::wave::pcm16;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

/// How often the device buffer is topped up.
const POLL: Duration = Duration::from_millis(5);
/// WASAPI buffer asked for.
const BUFFER_HNS: i64 = 1_000_000; // 100 ms
/// The device buffer is kept about this full (ms): the rest waits in the queue.
const DEVICE_FILL_MS: u32 = 30;
/// Queue: gathered after running dry before playing (ms) …
const START_MS: u32 = 40;
/// … and cut back to `START_MS` beyond this (ms): the sound stays close to the picture.
const MAX_MS: u32 = 150;
/// Pause before playback is tried again after a failure.
const RETRY: Duration = Duration::from_secs(2);

struct Shared {
    /// (format, queue): a new format replaces the queue.
    q: Mutex<(Option<(u32, u16)>, Jitter)>,
    /// Bumped on each format change (the thread reopens the device).
    generation: AtomicU32,
    /// f32 bits.
    volume: AtomicU32,
    stop: AtomicBool,
}

/// Plays pushed 16-bit stereo samples until dropped.
pub struct Player {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

fn jitter_for(rate: u32) -> Jitter {
    Jitter::new((rate * START_MS / 1000) as usize, (rate * MAX_MS / 1000) as usize)
}

impl Player {
    pub fn start() -> std::io::Result<Player> {
        let shared = Arc::new(Shared {
            q: Mutex::new((None, jitter_for(48_000))),
            generation: AtomicU32::new(0),
            volume: AtomicU32::new(1.0f32.to_bits()),
            stop: AtomicBool::new(false),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new().name("audio-play".into()).spawn(move || run(s))?;
        Ok(Player { shared, thread: Some(thread) })
    }

    /// The samples that follow are at this rate (stereo only).
    pub fn set_format(&self, rate: u32, channels: u16) {
        let mut q = self.shared.q.lock().unwrap();
        if q.0 != Some((rate, channels)) {
            *q = (Some((rate, channels)), jitter_for(rate));
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn push(&self, samples: &[i16]) {
        let mut q = self.shared.q.lock().unwrap();
        if q.0.is_some() {
            q.1.push(samples);
        }
    }

    /// 0.0 = silent, 1.0 = as captured (up to 2.0).
    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(s: Arc<Shared>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    while !s.stop.load(Ordering::Acquire) {
        let fmt = s.q.lock().unwrap().0;
        let Some((rate, channels)) = fmt else {
            std::thread::sleep(POLL);
            continue;
        };
        let generation = s.generation.load(Ordering::Acquire);
        if let Err(e) = play(&s, rate, channels, generation) {
            eprintln!("audio: playback: {e}");
            let t = Instant::now();
            while t.elapsed() < RETRY && !s.stop.load(Ordering::Acquire) {
                std::thread::sleep(POLL);
            }
        }
    }
    unsafe { CoUninitialize() };
}

/// Plays until stopped or the format changes (`Ok`), or the device fails.
fn play(s: &Shared, rate: u32, channels: u16, generation: u32) -> windows::core::Result<()> {
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = e.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = pcm16(rate, channels);
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &fmt,
            None,
        )?;
        let size = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        client.Start()?;
        let fill = (rate * DEVICE_FILL_MS / 1000).min(size);
        let mut buf = Vec::new();
        let r = loop {
            if s.stop.load(Ordering::Acquire) || s.generation.load(Ordering::Acquire) != generation {
                break Ok(());
            }
            let padding = client.GetCurrentPadding()?;
            let want = fill.saturating_sub(padding);
            if want > 0 {
                buf.resize(want as usize * channels as usize, 0);
                let gain = f32::from_bits(s.volume.load(Ordering::Relaxed));
                s.q.lock().unwrap().1.pull(&mut buf, gain);
                let p = render.GetBuffer(want)?;
                std::ptr::copy_nonoverlapping(buf.as_ptr() as *const u8, p, buf.len() * 2);
                render.ReleaseBuffer(want, 0)?;
            }
            std::thread::sleep(POLL);
        };
        let _ = client.Stop();
        r
    }
}
