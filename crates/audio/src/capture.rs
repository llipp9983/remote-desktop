//! WASAPI loopback: what the default output device plays.
use crate::wave::{mix_format, to_s16_stereo, MixFormat};
use crate::CHANNELS;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

/// How often captured packets are collected (and handed on).
const POLL: Duration = Duration::from_millis(10);
/// WASAPI buffer asked for (holds what arrives between polls).
const BUFFER_HNS: i64 = 2_000_000; // 200 ms
/// How often the default output device is checked (the user may switch to
/// headphones: capture follows).
const DEVICE_CHECK: Duration = Duration::from_secs(2);
/// Pause before capture is tried again after a failure (no device, etc.).
const RETRY: Duration = Duration::from_secs(2);

/// What [`Loopback`] hands on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    /// Before the first samples, and again when the device changes.
    Format { rate: u32, channels: u16 },
    /// Interleaved 16-bit stereo. Nothing comes while nothing plays.
    Pcm(Vec<i16>),
}

/// Records the default output device on a thread of its own until dropped.
pub struct Loopback {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Loopback {
    /// `sink` gets the chunks on the capture thread; returning `false` ends
    /// the capture.
    pub fn start(sink: impl FnMut(Chunk) -> bool + Send + 'static) -> std::io::Result<Loopback> {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("audio-loopback".into())
            .spawn(move || run(s, sink))?;
        Ok(Loopback { stop, thread: Some(thread) })
    }

    /// The capture thread ended (its sink said so).
    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(stop: Arc<AtomicBool>, mut sink: impl FnMut(Chunk) -> bool) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    while !stop.load(Ordering::Acquire) {
        match capture(&stop, &mut sink) {
            Ok(true) => continue, // the device changed: start over at once
            Ok(false) => break,   // the sink is done, or asked to stop
            Err(e) => {
                eprintln!("audio: loopback: {e}");
                let t = Instant::now();
                while t.elapsed() < RETRY && !stop.load(Ordering::Acquire) {
                    std::thread::sleep(POLL);
                }
            }
        }
    }
    unsafe { CoUninitialize() };
}

fn default_device() -> windows::core::Result<(IMMDevice, String)> {
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let d = e.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = d.GetId()?;
        let s = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok((d, s))
    }
}

/// Captures from the current default device. `Ok(true)`: it is no longer the
/// default (start over); `Ok(false)`: stop.
fn capture(stop: &AtomicBool, sink: &mut impl FnMut(Chunk) -> bool) -> windows::core::Result<bool> {
    let (device, id) = default_device()?;
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = client.GetMixFormat()?;
        let mix: Option<MixFormat> = mix_format(fmt);
        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, BUFFER_HNS, 0, fmt, None);
        CoTaskMemFree(Some(fmt as *const _));
        init?;
        let Some(mix) = mix else {
            return Err(windows::core::Error::new(windows::core::HRESULT(0x8889_0008u32 as i32), "unsupported mix format"));
        };
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        if !sink(Chunk::Format { rate: mix.rate, channels: CHANNELS }) {
            return Ok(false);
        }
        let frame_bytes = mix.sample.bytes() * mix.channels as usize;
        let mut checked = Instant::now();
        let r = loop {
            if stop.load(Ordering::Acquire) {
                break Ok(false);
            }
            let mut out = Vec::new();
            loop {
                let n = cap.GetNextPacketSize()?;
                if n == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    out.resize(out.len() + frames as usize * 2, 0);
                } else {
                    let bytes = std::slice::from_raw_parts(data, frames as usize * frame_bytes);
                    to_s16_stereo(bytes, mix.sample, mix.channels, &mut out);
                }
                cap.ReleaseBuffer(frames)?;
            }
            if !out.is_empty() && !sink(Chunk::Pcm(out)) {
                break Ok(false);
            }
            if checked.elapsed() >= DEVICE_CHECK {
                checked = Instant::now();
                if default_device().map(|(_, now)| now != id).unwrap_or(false) {
                    break Ok(true);
                }
            }
            std::thread::sleep(POLL);
        };
        let _ = client.Stop();
        r
    }
}
