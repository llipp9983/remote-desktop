//! Media Foundation H.264 encoder: the hardware (async) MFT on the capture adapter
//! when there is one, otherwise the Microsoft software MFT fed from a CPU copy.
//!
//! # Latency
//! The encoder runs in low-latency mode with no B-frames, so every input produces
//! one output. [`Encoder::encode`] submits the frame and then waits (up to
//! [`OUTPUT_WAIT`]) until every frame submitted so far has come out, so normally the
//! frame comes back from the same call. If an output is late (first IDR, GPU busy)
//! it is returned by the next `encode` or [`Encoder::poll`] together with anything
//! else ready (Annex B concatenation, oldest first), so the encoder never stays
//! behind and P-frames are never lost. If the wait times out, the outstanding count
//! resets, so an output the MFT never produces costs one wait, not one per call.
//! Late P-frames that precede a keyframe in the same batch are dropped (nothing
//! after an IDR references them), so a keyframe batch always starts with the
//! keyframe. On a static screen, call `poll` every ~10 ms so a late frame is not
//! held until the next screen change.
use crate::{mf_init, Ctx, Gpu, MediaError};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use windows::core::{implement, IUnknown, Interface, Ref, GUID};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;

/// How long `encode` waits for the frame it just submitted to come out.
pub const OUTPUT_WAIT: Duration = Duration::from_millis(40);
/// How long `encode` waits for an async MFT to ask for input before giving up.
const INPUT_WAIT: Duration = Duration::from_millis(1000);
/// `CODECAPI_AVEncMPVGOPSize`: 0 = no periodic keyframes (keyframes only on request
/// with `CODECAPI_AVEncVideoForceKeyFrame`, plus the first one).
const GOP_INFINITE: u32 = 0;

/// One encoded access unit (or several, concatenated) in Annex B format.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// An MF event delivered from the MF work queue thread.
struct SendEvent(windows::core::Result<IMFMediaEvent>);
// SAFETY: MF media events are free-threaded COM objects.
unsafe impl Send for SendEvent {}

/// `IMFAsyncCallback` for `BeginGetEvent`: forwards each event into a channel. The
/// event generator is passed as the async state, so the callback holds no reference
/// to the MFT (no cycle).
#[implement(IMFAsyncCallback)]
struct EventCallback {
    tx: Sender<SendEvent>,
}

impl IMFAsyncCallback_Impl for EventCallback_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        let result = result.ok()?;
        let event = unsafe { result.GetState() }
            .and_then(|state| state.cast::<IMFMediaEventGenerator>())
            .and_then(|generator| unsafe { generator.EndGetEvent(result) });
        _ = self.tx.send(SendEvent(event));
        Ok(())
    }
}

/// Waits for async MFT events with a timeout (`IMFMediaEventGenerator::GetEvent`
/// can only block forever or not at all).
struct EventPump {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    rx: Receiver<SendEvent>,
    pending: bool,
}

impl EventPump {
    fn new(generator: IMFMediaEventGenerator) -> EventPump {
        let (tx, rx) = mpsc::channel();
        EventPump {
            generator,
            callback: EventCallback { tx }.into(),
            rx,
            pending: false,
        }
    }

    /// The next event, or `None` if none arrived within `timeout`.
    fn next(&mut self, timeout: Duration) -> Result<Option<IMFMediaEvent>, MediaError> {
        if !self.pending {
            let state: IUnknown = self.generator.cast().ctx("event generator as IUnknown")?;
            unsafe { self.generator.BeginGetEvent(&self.callback, &state) }.ctx("BeginGetEvent")?;
            self.pending = true;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(SendEvent(event)) => {
                self.pending = false;
                event.map(Some).ctx("EndGetEvent")
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => unreachable!("the pump owns the sender"),
        }
    }
}

enum Input {
    /// Hardware MFT: samples wrap the NV12 texture itself.
    Gpu,
    /// Software MFT: the NV12 texture is copied to system memory.
    Cpu {
        context: ID3D11DeviceContext,
        staging: ID3D11Texture2D,
    },
}

/// H.264 encoder. `Send` (see the crate-level threading rule).
pub struct Encoder {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    hardware: bool,
    name: String,
    events: Option<EventPump>,
    input: Input,
    _manager: Option<IMFDXGIDeviceManager>,
    output_type: IMFMediaType,
    input_id: u32,
    output_id: u32,
    provides_samples: bool,
    output_size: u32,
    need_input: u32,
    ready: VecDeque<EncodedFrame>,
    /// Frames passed to `ProcessInput` whose output has not been pulled yet.
    /// Reset to 0 when a wait times out with no event, so an MFT that drops an
    /// output (rate-control skip, an output-less stream change) cannot make every
    /// later call wait the full `OUTPUT_WAIT`; outputs arriving after the reset
    /// saturate at 0 and are returned by the next call or `poll`.
    outstanding: u64,
    width: u32,
    height: u32,
    fps: u32,
    frame_index: u64,
}

// SAFETY: the MFTs and D3D objects used are free-threaded (MTA); see the crate-level
// threading rule. `Encoder` is not `Sync`.
unsafe impl Send for Encoder {}

struct Settings {
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
}

impl Encoder {
    /// Hardware H.264 MFT on `gpu`'s adapter if available, else the software MFT.
    pub fn new(
        gpu: &Gpu,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Encoder, MediaError> {
        let s = check_settings(width, height, fps, bitrate_kbps)?;
        mf_init()?;
        let mut failures = Vec::new();
        for (activate, name) in hardware_encoders()? {
            match Encoder::hardware(gpu, &activate, &name, &s) {
                Ok(enc) => return Ok(enc),
                Err(e) => failures.push(format!("{name}: {e}")),
            }
            unsafe { _ = activate.ShutdownObject() };
        }
        let enc = Encoder::software_inner(gpu, &s)?;
        eprintln!(
            "media: no hardware H.264 encoder usable ({}); using {}",
            if failures.is_empty() {
                "none found".to_string()
            } else {
                failures.join("; ")
            },
            enc.name
        );
        Ok(enc)
    }

    /// Always the Microsoft software H.264 MFT (the fallback path of [`Encoder::new`]).
    pub fn new_software(
        gpu: &Gpu,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Encoder, MediaError> {
        let s = check_settings(width, height, fps, bitrate_kbps)?;
        mf_init()?;
        Encoder::software_inner(gpu, &s)
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// Friendly name of the MFT in use.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Changes the CBR target bitrate on the fly. Failures are logged, not fatal.
    pub fn set_bitrate(&mut self, kbps: u32) {
        let ok = self.codec.as_ref().map(|c| {
            set_codec(
                c,
                &CODECAPI_AVEncCommonMeanBitRate,
                VARIANT::from(kbps.saturating_mul(1000)),
            )
        });
        if !matches!(ok, Some(Ok(()))) {
            eprintln!("media: set_bitrate({kbps}) not applied: {ok:?}");
        }
    }

    /// Encodes one NV12 texture of the configured size. Returns the encoded frame
    /// (see the module docs for the latency rule); `force_keyframe` makes this
    /// frame an IDR frame.
    pub fn encode(
        &mut self,
        nv12: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, MediaError> {
        if force_keyframe {
            match &self.codec {
                Some(c) => set_codec(c, &CODECAPI_AVEncVideoForceKeyFrame, VARIANT::from(1u32))
                    .ctx("CODECAPI_AVEncVideoForceKeyFrame")?,
                None => return Err(MediaError::Unsupported("encoder has no ICodecAPI".into())),
            }
        }
        let sample = self.make_sample(nv12)?;
        if self.events.is_some() {
            if !self.pump_until(INPUT_WAIT, |e| e.need_input > 0)? {
                return Err(MediaError::Timeout("METransformNeedInput"));
            }
            unsafe { self.transform.ProcessInput(self.input_id, &sample, 0) }
                .ctx("ProcessInput")?;
            self.need_input -= 1;
            self.outstanding += 1;
            // Wait for this frame and any earlier late ones, so a late output never
            // leaves the encoder one frame behind for good.
            if !self.pump_until(OUTPUT_WAIT, |e| e.outstanding == 0)? {
                // Timed out with the event queue empty: resynchronize (see field doc).
                self.outstanding = 0;
            }
        } else {
            unsafe { self.transform.ProcessInput(self.input_id, &sample, 0) }
                .ctx("ProcessInput")?;
            while self.pull_output()? {}
            self.outstanding = 0;
        }
        Ok(self.take_ready())
    }

    /// Non-blocking: returns outputs that became ready since the last call (batched
    /// like `encode`), or `None`. An output that missed `encode`'s wait is otherwise
    /// only returned by the next `encode`, so a caller with a static screen (no new
    /// frames to encode) should call `poll` every ~10 ms so a late frame is not held.
    pub fn poll(&mut self) -> Result<Option<EncodedFrame>, MediaError> {
        if self.events.is_some() {
            self.pump_until(Duration::ZERO, |_| false)?;
        }
        Ok(self.take_ready())
    }

    /// Pretends one submitted frame produced no output (for tests of the resync).
    #[doc(hidden)]
    pub fn simulate_missing_output(&mut self) {
        self.outstanding += 1;
    }

    fn hardware(
        gpu: &Gpu,
        activate: &IMFActivate,
        name: &str,
        s: &Settings,
    ) -> Result<Encoder, MediaError> {
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.ctx("IMFActivate::ActivateObject")?;
        let attrs = unsafe { transform.GetAttributes() }.ctx("IMFTransform::GetAttributes")?;
        let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if is_async {
            unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                .ctx("MF_TRANSFORM_ASYNC_UNLOCK")?;
        }
        unsafe { _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        let mut token = 0;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
            .ctx("MFCreateDXGIDeviceManager")?;
        let manager = manager.expect("MFCreateDXGIDeviceManager returned no manager");
        unsafe { manager.ResetDevice(&gpu.device, token) }
            .ctx("IMFDXGIDeviceManager::ResetDevice")?;
        // Fails on an MFT that belongs to another adapter.
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
            .ctx("MFT_MESSAGE_SET_D3D_MANAGER")?;
        let events = if is_async {
            let generator: IMFMediaEventGenerator = transform
                .cast()
                .ctx("async MFT as IMFMediaEventGenerator")?;
            Some(EventPump::new(generator))
        } else {
            None
        };
        Encoder::finish(
            transform,
            name.to_string(),
            true,
            events,
            Input::Gpu,
            Some(manager),
            s,
        )
    }

    fn software_inner(gpu: &Gpu, s: &Settings) -> Result<Encoder, MediaError> {
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .ctx("CoCreateInstance(CLSID_MSH264EncoderMFT)")?;
        unsafe {
            if let Ok(attrs) = transform.GetAttributes() {
                _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: s.width,
            Height: s.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let staging = create_texture(&gpu.device, &desc)?;
        let input = Input::Cpu {
            context: gpu.context.clone(),
            staging,
        };
        Encoder::finish(
            transform,
            "Microsoft H.264 software encoder".into(),
            false,
            None,
            input,
            None,
            s,
        )
    }

    /// Codec settings, media types and start of streaming (shared by both paths).
    fn finish(
        transform: IMFTransform,
        name: String,
        hardware: bool,
        events: Option<EventPump>,
        input: Input,
        manager: Option<IMFDXGIDeviceManager>,
        s: &Settings,
    ) -> Result<Encoder, MediaError> {
        let (input_id, output_id) = stream_ids(&transform);
        let codec: Option<ICodecAPI> = transform.cast().ok();
        if let Some(c) = &codec {
            let settings: [(&GUID, VARIANT, &str); 5] = [
                (
                    &CODECAPI_AVLowLatencyMode,
                    VARIANT::from(true),
                    "AVLowLatencyMode",
                ),
                (
                    &CODECAPI_AVEncCommonRateControlMode,
                    VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                    "CBR",
                ),
                (
                    &CODECAPI_AVEncCommonMeanBitRate,
                    VARIANT::from(s.bitrate_kbps * 1000),
                    "MeanBitRate",
                ),
                (
                    &CODECAPI_AVEncMPVDefaultBPictureCount,
                    VARIANT::from(0u32),
                    "BPictureCount=0",
                ),
                (
                    &CODECAPI_AVEncMPVGOPSize,
                    VARIANT::from(GOP_INFINITE),
                    "GOPSize",
                ),
            ];
            for (api, value, what) in settings {
                let wanted = u32::try_from(&value).ok();
                if let Err(e) = set_codec(c, api, value) {
                    // Some MFTs reject a write of a value they already use, and the
                    // NVIDIA MFT does not expose the B-frame count at all (low-latency
                    // mode already means no B-frames: one output per input).
                    let current = unsafe { c.GetValue(api) }
                        .ok()
                        .and_then(|v| u32::try_from(&v).ok());
                    let b_frames_hidden =
                        *api == CODECAPI_AVEncMPVDefaultBPictureCount && current.is_none();
                    if !b_frames_hidden && (wanted.is_none() || current != wanted) {
                        eprintln!(
                            "media: {name}: {what} not accepted ({e}); current value {current:?}"
                        );
                    }
                }
            }
        }

        let output_type = unsafe { MFCreateMediaType() }.ctx("MFCreateMediaType")?;
        unsafe {
            output_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ctx("MF_MT_MAJOR_TYPE")?;
            output_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .ctx("MF_MT_SUBTYPE")?;
            output_type
                .SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate_kbps * 1000)
                .ctx("MF_MT_AVG_BITRATE")?;
            output_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))
                .ctx("MF_MT_FRAME_SIZE")?;
            output_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))
                .ctx("MF_MT_FRAME_RATE")?;
            output_type
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
                .ctx("MF_MT_PIXEL_ASPECT_RATIO")?;
            output_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ctx("MF_MT_INTERLACE_MODE")?;
            output_type
                .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)
                .ctx("MF_MT_MPEG2_PROFILE")?;
            transform
                .SetOutputType(output_id, &output_type, 0)
                .ctx("SetOutputType(H.264)")?;
        }

        let input_type = nv12_input_type(&transform, input_id)?;
        unsafe {
            input_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))
                .ctx("MF_MT_FRAME_SIZE")?;
            input_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))
                .ctx("MF_MT_FRAME_RATE")?;
            input_type
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
                .ctx("MF_MT_PIXEL_ASPECT_RATIO")?;
            input_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ctx("MF_MT_INTERLACE_MODE")?;
            transform
                .SetInputType(input_id, &input_type, 0)
                .ctx("SetInputType(NV12)")?;
        }

        let info =
            unsafe { transform.GetOutputStreamInfo(output_id) }.ctx("GetOutputStreamInfo")?;
        let provides_samples = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("NOTIFY_BEGIN_STREAMING")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("NOTIFY_START_OF_STREAM")?;
        }
        Ok(Encoder {
            transform,
            codec,
            hardware,
            name,
            events,
            input,
            _manager: manager,
            output_type,
            input_id,
            output_id,
            provides_samples,
            output_size: info.cbSize.max(s.width * s.height * 3 / 2),
            need_input: 0,
            ready: VecDeque::new(),
            outstanding: 0,
            width: s.width,
            height: s.height,
            fps: s.fps,
            frame_index: 0,
        })
    }

    fn make_sample(&mut self, nv12: &ID3D11Texture2D) -> Result<IMFSample, MediaError> {
        let buffer = match &self.input {
            Input::Gpu => {
                let buffer =
                    unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12, 0, false) }
                        .ctx("MFCreateDXGISurfaceBuffer")?;
                let len = buffer
                    .cast::<IMF2DBuffer>()
                    .and_then(|b| unsafe { b.GetContiguousLength() })
                    .ctx("IMF2DBuffer::GetContiguousLength")?;
                unsafe { buffer.SetCurrentLength(len) }.ctx("SetCurrentLength")?;
                buffer
            }
            Input::Cpu { context, staging } => {
                let (w, h) = (self.width as usize, self.height as usize);
                let len = w * h * 3 / 2;
                let buffer =
                    unsafe { MFCreateMemoryBuffer(len as u32) }.ctx("MFCreateMemoryBuffer")?;
                unsafe {
                    context.CopyResource(staging, nv12);
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    context
                        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .ctx("Map(NV12 staging)")?;
                    let mut dst = std::ptr::null_mut();
                    let locked = buffer
                        .Lock(&mut dst, None, None)
                        .ctx("IMFMediaBuffer::Lock");
                    if let Ok(()) = locked {
                        let src = mapped.pData as *const u8;
                        let pitch = mapped.RowPitch as usize;
                        // Y rows, then interleaved UV rows (the UV plane follows Y in a
                        // mapped NV12 texture, at RowPitch * Height).
                        for row in 0..h + h / 2 {
                            std::ptr::copy_nonoverlapping(
                                src.add(row * pitch),
                                dst.add(row * w),
                                w,
                            );
                        }
                        _ = buffer.Unlock();
                    }
                    context.Unmap(staging, 0);
                    locked?;
                    buffer
                        .SetCurrentLength(len as u32)
                        .ctx("SetCurrentLength")?;
                }
                buffer
            }
        };
        let sample = unsafe { MFCreateSample() }.ctx("MFCreateSample")?;
        let duration = 10_000_000 / self.fps as i64;
        unsafe {
            sample.AddBuffer(&buffer).ctx("IMFSample::AddBuffer")?;
            sample
                .SetSampleTime(self.frame_index as i64 * duration)
                .ctx("SetSampleTime")?;
            sample
                .SetSampleDuration(duration)
                .ctx("SetSampleDuration")?;
        }
        self.frame_index += 1;
        Ok(sample)
    }

    /// Handles async MFT events until `done(self)` or `timeout`; returns `done`.
    fn pump_until(
        &mut self,
        timeout: Duration,
        done: impl Fn(&Encoder) -> bool,
    ) -> Result<bool, MediaError> {
        let deadline = Instant::now() + timeout;
        loop {
            if done(self) {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let pump = self.events.as_mut().expect("pump_until on a sync MFT");
            let Some(event) = pump.next(left)? else {
                return Ok(false);
            };
            let kind = unsafe { event.GetType() }.ctx("IMFMediaEvent::GetType")?;
            let status = unsafe { event.GetStatus() }.ctx("IMFMediaEvent::GetStatus")?;
            if status.is_err() {
                return Err(MediaError::Win {
                    context: "encoder event",
                    source: status.into(),
                });
            }
            let kind = MF_EVENT_TYPE(kind as i32);
            if kind == METransformNeedInput {
                self.need_input += 1;
            } else if kind == METransformHaveOutput {
                self.pull_output()?;
            }
        }
    }

    /// One `ProcessOutput`; returns `false` when the MFT needs more input.
    fn pull_output(&mut self) -> Result<bool, MediaError> {
        let sample = if self.provides_samples {
            None
        } else {
            let sample = unsafe { MFCreateSample() }.ctx("MFCreateSample")?;
            let buffer =
                unsafe { MFCreateMemoryBuffer(self.output_size) }.ctx("MFCreateMemoryBuffer")?;
            unsafe { sample.AddBuffer(&buffer) }.ctx("AddBuffer")?;
            Some(sample)
        };
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output_id,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let result = unsafe { self.transform.ProcessOutput(0, &mut out, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut out[0].pSample) };
        drop(unsafe { ManuallyDrop::take(&mut out[0].pEvents) });
        match result {
            Ok(()) => {
                let sample = sample.ok_or(MediaError::Unsupported(
                    "ProcessOutput gave no sample".into(),
                ))?;
                let frame = self.read_frame(&sample)?;
                self.outstanding = self.outstanding.saturating_sub(1);
                self.ready.push_back(frame);
                Ok(true)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    self.transform
                        .SetOutputType(self.output_id, &self.output_type, 0)
                }
                .ctx("SetOutputType after stream change")?;
                Ok(true)
            }
            Err(e) => Err(MediaError::Win {
                context: "ProcessOutput",
                source: e,
            }),
        }
    }

    fn read_frame(&self, sample: &IMFSample) -> Result<EncodedFrame, MediaError> {
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.ctx("ConvertToContiguousBuffer")?;
        let mut data = Vec::new();
        unsafe {
            let mut ptr = std::ptr::null_mut();
            let mut len = 0;
            buffer
                .Lock(&mut ptr, None, Some(&mut len))
                .ctx("IMFMediaBuffer::Lock")?;
            data.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize));
            _ = buffer.Unlock();
        }
        let clean_point =
            unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
        let keyframe = clean_point || has_nal(&data, 5);
        if keyframe && !has_nal(&data, 7) {
            // Make every keyframe self-contained: prepend SPS/PPS if the MFT keeps
            // them only in the media type.
            if let Some(header) = self.sequence_header() {
                data.splice(0..0, header);
            }
        }
        Ok(EncodedFrame { data, keyframe })
    }

    fn sequence_header(&self) -> Option<Vec<u8>> {
        let current = unsafe { self.transform.GetOutputCurrentType(self.output_id) }.ok()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { current.GetAllocatedBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut ptr, &mut len) }
            .ok()?;
        let header = unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec();
        unsafe { CoTaskMemFree(Some(ptr as *const _)) };
        Some(header)
    }

    fn take_ready(&mut self) -> Option<EncodedFrame> {
        take_batch(&mut self.ready)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            // Ends an outstanding BeginGetEvent (completes it with MF_E_SHUTDOWN).
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                _ = shutdown.Shutdown();
            }
        }
    }
}

/// Joins queued outputs (oldest first) into one Annex B unit. Frames before the last
/// keyframe are dropped: nothing after an IDR references them, and the batch then
/// starts with the keyframe, so `keyframe` means "decodable from here".
fn take_batch(ready: &mut VecDeque<EncodedFrame>) -> Option<EncodedFrame> {
    if let Some(last_key) = ready.iter().rposition(|f| f.keyframe) {
        ready.drain(..last_key);
    }
    let mut first = ready.pop_front()?;
    while let Some(next) = ready.pop_front() {
        first.data.extend_from_slice(&next.data);
    }
    Some(first)
}

fn check_settings(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<Settings, MediaError> {
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || fps == 0
        || bitrate_kbps == 0
    {
        return Err(MediaError::Unsupported(format!(
            "encoder settings {width}x{height} @{fps} fps {bitrate_kbps} kbps"
        )));
    }
    Ok(Settings {
        width,
        height,
        fps,
        bitrate_kbps,
    })
}

/// Hardware NV12 -> H.264 encoder MFTs in merit order, with their friendly names.
fn hardware_encoders() -> Result<Vec<(IMFActivate, String)>, MediaError> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )
    }
    .ctx("MFTEnumEx(hardware H.264 encoders)")?;
    let mut out = Vec::new();
    if list.is_null() {
        return Ok(out);
    }
    for i in 0..count as usize {
        // Take ownership of each reference; the array itself is CoTaskMemFree'd.
        if let Some(activate) = unsafe { std::ptr::replace(list.add(i), None) } {
            let name = friendly_name(&activate).unwrap_or_else(|| "hardware H.264 encoder".into());
            out.push((activate, name));
        }
    }
    unsafe { CoTaskMemFree(Some(list as *const _)) };
    Ok(out)
}

fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut ptr = windows::core::PWSTR::null();
    let mut len = 0;
    unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len) }
        .ok()?;
    let name = unsafe { ptr.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(ptr.0 as *const _)) };
    name
}

fn stream_ids(transform: &IMFTransform) -> (u32, u32) {
    let mut input = [0u32];
    let mut output = [0u32];
    match unsafe { transform.GetStreamIDs(&mut input, &mut output) } {
        Ok(()) => (input[0], output[0]),
        // E_NOTIMPL: fixed stream count, ids are 0-based.
        Err(_) => (0, 0),
    }
}

/// The MFT's own NV12 input type if it offers one (keeps its private attributes),
/// else a fresh one.
fn nv12_input_type(transform: &IMFTransform, input_id: u32) -> Result<IMFMediaType, MediaError> {
    let mut i = 0;
    while let Ok(t) = unsafe { transform.GetInputAvailableType(input_id, i) } {
        i += 1;
        if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
            return Ok(t);
        }
    }
    let t = unsafe { MFCreateMediaType() }.ctx("MFCreateMediaType")?;
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .ctx("MF_MT_MAJOR_TYPE")?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .ctx("MF_MT_SUBTYPE")?;
    }
    Ok(t)
}

fn set_codec(codec: &ICodecAPI, api: &GUID, value: VARIANT) -> windows::core::Result<()> {
    unsafe { codec.SetValue(api, &value) }
}

pub(crate) fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub(crate) fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, MediaError> {
    let mut tex = None;
    unsafe { device.CreateTexture2D(desc, None, Some(&mut tex)) }.ctx("CreateTexture2D")?;
    Ok(tex.expect("CreateTexture2D returned no texture"))
}

/// True if the Annex B stream contains a NAL unit of `nal_type` (5 = IDR, 7 = SPS).
pub(crate) fn has_nal(data: &[u8], nal_type: u8) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if data[i + 3] & 0x1f == nal_type {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(tag: u8, keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            data: vec![tag],
            keyframe,
        }
    }

    #[test]
    fn batch_concatenates_late_p_frames_in_order() {
        let mut q: VecDeque<_> = [frame(1, false), frame(2, false)].into();
        let b = take_batch(&mut q).unwrap();
        assert_eq!((b.data, b.keyframe), (vec![1, 2], false));
        assert!(take_batch(&mut q).is_none());
    }

    #[test]
    fn batch_starts_at_last_keyframe() {
        let mut q: VecDeque<_> = [frame(1, false), frame(2, true), frame(3, false)].into();
        let b = take_batch(&mut q).unwrap();
        assert_eq!((b.data, b.keyframe), (vec![2, 3], true));
        let mut q: VecDeque<_> = [frame(1, true), frame(2, false)].into();
        let b = take_batch(&mut q).unwrap();
        assert_eq!((b.data, b.keyframe), (vec![1, 2], true));
    }

    #[test]
    fn finds_nal_types_after_3_and_4_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 9, 9, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 7];
        assert!(has_nal(&data, 7));
        assert!(has_nal(&data, 8));
        assert!(has_nal(&data, 5));
        assert!(!has_nal(&data, 1));
        assert!(!has_nal(&[0, 0, 1], 5));
    }
}
