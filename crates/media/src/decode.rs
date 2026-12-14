//! Media Foundation H.264 decoder (Microsoft H.264 decoder MFT, low-latency mode)
//! producing NV12 frames in CPU memory.
use crate::encode::{create_texture, pack};
use crate::{create_device, mf_init, Ctx, MediaError};
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;

/// A decoded picture. Rows are `stride` bytes apart; `y` holds `height` rows and
/// `uv` (interleaved U,V) `height / 2` rows.
#[derive(Debug, Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

/// Output layout negotiated with the MFT.
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// Visible size (minimum display aperture).
    width: u32,
    height: u32,
    /// Coded height: where the UV plane starts, in rows.
    coded_height: u32,
    /// Output buffer size for samples we allocate.
    buffer_size: u32,
    provides_samples: bool,
}

/// DXVA (D3D11) decoding: output textures are read back through a staging copy.
struct Hw {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    _manager: IMFDXGIDeviceManager,
    /// NV12 staging texture with its (coded) size.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

/// H.264 decoder. Uses DXVA hardware decoding on the default adapter when the
/// decoder accepts it (frames are copied back to CPU memory), else software.
/// `Send` (see the crate-level threading rule).
pub struct Decoder {
    transform: IMFTransform,
    hw: Option<Hw>,
    input_id: u32,
    output_id: u32,
    layout: Option<Layout>,
    sample_time: i64,
}

// SAFETY: the MS H.264 decoder MFT is free-threaded (MTA); `Decoder` is not `Sync`.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Decoder, MediaError> {
        Decoder::create(true)
    }

    /// Software decoding only (no DXVA).
    pub fn new_software() -> Result<Decoder, MediaError> {
        Decoder::create(false)
    }

    /// True if frames are decoded on the GPU (DXVA).
    pub fn is_hardware(&self) -> bool {
        self.hw.is_some()
    }

    fn create(hardware: bool) -> Result<Decoder, MediaError> {
        mf_init()?;
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .ctx("CoCreateInstance(CLSID_MSH264DecoderMFT)")?;
        unsafe {
            let attrs = transform.GetAttributes().ctx("decoder GetAttributes")?;
            // MF_LOW_LATENCY is the attribute form of CODECAPI_AVLowLatencyMode.
            attrs.SetUINT32(&MF_LOW_LATENCY, 1).ctx("MF_LOW_LATENCY")?;
            if let Ok(codec) = transform.cast::<ICodecAPI>() {
                _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
        }
        let mut input = [0u32];
        let mut output = [0u32];
        let (input_id, output_id) = match unsafe { transform.GetStreamIDs(&mut input, &mut output) }
        {
            Ok(()) => (input[0], output[0]),
            Err(_) => (0, 0),
        };
        let input_type = unsafe { MFCreateMediaType() }.ctx("MFCreateMediaType")?;
        unsafe {
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ctx("MF_MT_MAJOR_TYPE")?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .ctx("MF_MT_SUBTYPE")?;
            input_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack(60, 1))
                .ctx("MF_MT_FRAME_RATE")?;
            transform
                .SetInputType(input_id, &input_type, 0)
                .ctx("decoder SetInputType(H.264)")?;
        }
        let hw = if hardware {
            enable_dxva(&transform)
        } else {
            None
        };
        let mut dec = Decoder {
            transform,
            hw,
            input_id,
            output_id,
            layout: None,
            sample_time: 0,
        };
        dec.negotiate_output()?;
        unsafe {
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("NOTIFY_BEGIN_STREAMING")?;
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("NOTIFY_START_OF_STREAM")?;
        }
        Ok(dec)
    }

    /// Feeds one or more Annex B access units; returns the newest picture they
    /// produced (older ones from the same call are dropped: latency first). A
    /// resolution change in the stream is followed automatically.
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Option<Nv12Frame>, MediaError> {
        if annexb.is_empty() {
            return Ok(None);
        }
        let sample = self.input_sample(annexb)?;
        let mut latest = None;
        let mut result = unsafe { self.transform.ProcessInput(self.input_id, &sample, 0) };
        if matches!(&result, Err(e) if e.code() == MF_E_NOTACCEPTING) {
            // Output pending: drain it, then the input is accepted.
            self.drain(&mut latest)?;
            result = unsafe { self.transform.ProcessInput(self.input_id, &sample, 0) };
        }
        result.ctx("decoder ProcessInput")?;
        self.drain(&mut latest)?;
        Ok(latest)
    }

    fn input_sample(&mut self, data: &[u8]) -> Result<IMFSample, MediaError> {
        let buffer =
            unsafe { MFCreateMemoryBuffer(data.len() as u32) }.ctx("MFCreateMemoryBuffer")?;
        unsafe {
            let mut ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .ctx("IMFMediaBuffer::Lock")?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            _ = buffer.Unlock();
            buffer
                .SetCurrentLength(data.len() as u32)
                .ctx("SetCurrentLength")?;
        }
        let sample = unsafe { MFCreateSample() }.ctx("MFCreateSample")?;
        unsafe {
            sample.AddBuffer(&buffer).ctx("AddBuffer")?;
            sample
                .SetSampleTime(self.sample_time)
                .ctx("SetSampleTime")?;
            sample.SetSampleDuration(166_667).ctx("SetSampleDuration")?;
        }
        self.sample_time += 166_667;
        Ok(sample)
    }

    /// Pulls every available output into `latest`.
    fn drain(&mut self, latest: &mut Option<Nv12Frame>) -> Result<(), MediaError> {
        loop {
            let layout = match self.layout {
                Some(l) => l,
                None => self.negotiate_output()?,
            };
            let sample = if layout.provides_samples {
                None
            } else {
                let sample = unsafe { MFCreateSample() }.ctx("MFCreateSample")?;
                let buffer = unsafe { MFCreateMemoryBuffer(layout.buffer_size) }
                    .ctx("MFCreateMemoryBuffer")?;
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
                    if let Some(sample) = sample {
                        let frame = match &mut self.hw {
                            Some(hw) => read_frame_hw(hw, &sample, &layout)?,
                            None => read_frame(&sample, &layout)?,
                        };
                        *latest = Some(frame);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e)
                    if e.code() == MF_E_TRANSFORM_STREAM_CHANGE
                        || e.code() == MF_E_TRANSFORM_TYPE_NOT_SET =>
                {
                    self.negotiate_output()?;
                }
                Err(e) => {
                    return Err(MediaError::Win {
                        context: "decoder ProcessOutput",
                        source: e,
                    })
                }
            }
        }
    }

    /// Selects the NV12 output type and records the frame layout it implies.
    fn negotiate_output(&mut self) -> Result<Layout, MediaError> {
        let mut i = 0;
        let chosen = loop {
            let t = unsafe { self.transform.GetOutputAvailableType(self.output_id, i) }
                .ctx("decoder GetOutputAvailableType(NV12)")?;
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
                break t;
            }
            i += 1;
        };
        unsafe { self.transform.SetOutputType(self.output_id, &chosen, 0) }
            .ctx("decoder SetOutputType(NV12)")?;
        let size = unsafe { chosen.GetUINT64(&MF_MT_FRAME_SIZE) }.ctx("MF_MT_FRAME_SIZE")?;
        let (coded_width, coded_height) = ((size >> 32) as u32, size as u32);
        let (mut width, mut height) = (coded_width, coded_height);
        let mut area = MFVideoArea::default();
        let blob = unsafe {
            std::slice::from_raw_parts_mut(
                &mut area as *mut MFVideoArea as *mut u8,
                std::mem::size_of::<MFVideoArea>(),
            )
        };
        if unsafe { chosen.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, blob, None) }.is_ok()
            && area.Area.cx > 0
            && area.Area.cy > 0
        {
            width = area.Area.cx as u32;
            height = area.Area.cy as u32;
        }
        let info = unsafe { self.transform.GetOutputStreamInfo(self.output_id) }
            .ctx("decoder GetOutputStreamInfo")?;
        let layout = Layout {
            width,
            height,
            coded_height,
            buffer_size: info.cbSize.max(coded_width * coded_height * 3 / 2),
            provides_samples: info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0,
        };
        self.layout = Some(layout);
        Ok(layout)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

/// Hands the decoder a D3D11 device so it decodes with DXVA. `None` (software
/// decoding) if anything on the way fails.
fn enable_dxva(transform: &IMFTransform) -> Option<Hw> {
    let aware = unsafe {
        transform
            .GetAttributes()
            .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE))
    }
    .unwrap_or(0);
    if aware == 0 {
        return None;
    }
    let (device, context) = create_device(None).ok()?;
    let mut token = 0;
    let mut manager = None;
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }.ok()?;
    let manager = manager?;
    unsafe { manager.ResetDevice(&device, token) }.ok()?;
    unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
        .ok()?;
    Some(Hw {
        context,
        device,
        _manager: manager,
        staging: None,
    })
}

fn read_frame_hw(
    hw: &mut Hw,
    sample: &IMFSample,
    layout: &Layout,
) -> Result<Nv12Frame, MediaError> {
    let buffer = unsafe { sample.GetBufferByIndex(0) }.ctx("GetBufferByIndex")?;
    let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() else {
        // Not a GPU buffer after all: system-memory path.
        return read_frame(sample, layout);
    };
    let mut raw = std::ptr::null_mut();
    unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
        .ctx("IMFDXGIBuffer::GetResource")?;
    // SAFETY: GetResource returned an owned ID3D11Texture2D reference.
    let tex = unsafe { ID3D11Texture2D::from_raw(raw) };
    let index = unsafe { dxgi.GetSubresourceIndex() }.ctx("GetSubresourceIndex")?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    let staging = match &hw.staging {
        Some((t, w, h)) if (*w, *h) == (desc.Width, desc.Height) => t.clone(),
        _ => {
            let sdesc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let t = create_texture(&hw.device, &sdesc)?;
            hw.staging = Some((t.clone(), desc.Width, desc.Height));
            t
        }
    };
    let (h, coded_h) = (layout.height as usize, desc.Height as usize);
    unsafe {
        hw.context
            .CopySubresourceRegion(&staging, 0, 0, 0, 0, &tex, index, None);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        hw.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ctx("Map(decoded NV12)")?;
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        let y = std::slice::from_raw_parts(base, pitch * h).to_vec();
        let uv = std::slice::from_raw_parts(base.add(pitch * coded_h), pitch * (h / 2)).to_vec();
        hw.context.Unmap(&staging, 0);
        Ok(Nv12Frame {
            width: layout.width,
            height: layout.height,
            stride: pitch as u32,
            y,
            uv,
        })
    }
}

fn read_frame(sample: &IMFSample, layout: &Layout) -> Result<Nv12Frame, MediaError> {
    let buffer = unsafe { sample.GetBufferByIndex(0) }.ctx("GetBufferByIndex")?;
    let (h, coded_h) = (layout.height as usize, layout.coded_height as usize);
    let copy = |base: *const u8, pitch: usize, len: usize| -> Result<Nv12Frame, MediaError> {
        let y_len = pitch * h;
        let uv_off = pitch * coded_h;
        let uv_len = pitch * (h / 2);
        if uv_off + uv_len > len {
            return Err(MediaError::Unsupported(format!(
                "decoder buffer {len} B too small for {}x{} pitch {pitch}",
                layout.width, layout.height
            )));
        }
        // SAFETY: bounds checked against the locked buffer length above.
        let (y, uv) = unsafe {
            (
                std::slice::from_raw_parts(base, y_len).to_vec(),
                std::slice::from_raw_parts(base.add(uv_off), uv_len).to_vec(),
            )
        };
        Ok(Nv12Frame {
            width: layout.width,
            height: layout.height,
            stride: pitch as u32,
            y,
            uv,
        })
    };
    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        if unsafe { buffer2d.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
            let len = unsafe { buffer2d.GetContiguousLength() }.unwrap_or(0) as usize;
            let result = if pitch > 0 {
                copy(
                    scan0,
                    pitch as usize,
                    len.max(pitch as usize * (coded_h + coded_h / 2)),
                )
            } else {
                Err(MediaError::Unsupported(format!(
                    "bottom-up NV12 (pitch {pitch})"
                )))
            };
            unsafe { _ = buffer2d.Unlock2D() };
            return result;
        }
    }
    let mut ptr = std::ptr::null_mut();
    let mut len = 0;
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }.ctx("IMFMediaBuffer::Lock")?;
    // Contiguous NV12: pitch = coded width = len / (coded_h * 1.5).
    let pitch = if coded_h > 0 {
        len as usize * 2 / (coded_h * 3)
    } else {
        0
    };
    let result = copy(ptr, pitch, len as usize);
    unsafe { _ = buffer.Unlock() };
    result
}
