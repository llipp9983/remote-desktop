//! BGRA -> NV12 (BT.709, limited range) on the GPU with `ID3D11VideoProcessor`.
use crate::encode::create_texture;
use crate::{Ctx, Gpu, MediaError};
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};

/// Output textures rotate through a small ring so a texture handed to an
/// asynchronous encoder is not overwritten by the next conversion right away.
const RING: usize = 4;

/// D3D11_VIDEO_PROCESSOR_COLOR_SPACE bits: Usage:1, RGB_Range:1 (0 = full 0-255),
/// YCbCr_Matrix:1 (1 = BT.709), YCbCr_xvYCC:1, Nominal_Range:2 (1 = 16-235).
const CS_RGB_FULL: u32 = 0;
const CS_YUV_709_LIMITED: u32 = (1 << 2) | (1 << 4);

pub struct Nv12Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    /// Input view of the last source texture (the capturer reuses one texture).
    input: Option<Input>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

struct Input {
    source: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
    /// Some drivers (NVIDIA) refuse input views on textures without
    /// `D3D11_BIND_RENDER_TARGET`; such sources are copied into this first.
    copy: Option<ID3D11Texture2D>,
}

// SAFETY: see the crate-level threading rule (multithread-protected device).
unsafe impl Send for Nv12Converter {}

impl Nv12Converter {
    /// Converts `width`x`height` BGRA textures into `width`x`height` NV12 textures
    /// (both even; a source of another size is scaled to fit).
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Result<Nv12Converter, MediaError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::Unsupported(format!(
                "NV12 size {width}x{height}"
            )));
        }
        let video_device: ID3D11VideoDevice = gpu.device.cast().ctx("ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = gpu.context.cast().ctx("ID3D11VideoContext")?;
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
            .ctx("CreateVideoProcessorEnumerator")?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .ctx("CreateVideoProcessor")?;
        unsafe {
            let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: CS_RGB_FULL,
            };
            let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: CS_YUV_709_LIMITED,
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output_cs);
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut outputs = Vec::with_capacity(RING);
        for _ in 0..RING {
            let mut tex = None;
            unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .ctx("CreateTexture2D(NV12)")?;
            let tex = tex.expect("CreateTexture2D returned no texture");
            let mut view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &tex,
                    &enumerator,
                    &view_desc,
                    Some(&mut view),
                )
            }
            .ctx("CreateVideoProcessorOutputView")?;
            outputs.push((tex, view.expect("no output view")));
        }
        Ok(Nv12Converter {
            video_device,
            video_context,
            enumerator,
            processor,
            outputs,
            next: 0,
            input: None,
            device: gpu.device.clone(),
            context: gpu.context.clone(),
        })
    }

    /// Converts `bgra` into the next NV12 texture of the ring and returns it. The
    /// returned texture is overwritten [`RING`] (4) calls later.
    pub fn convert(&mut self, bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D, MediaError> {
        let cached = matches!(&self.input, Some(i) if &i.source == bgra);
        if !cached {
            self.input = Some(self.input_for(bgra)?);
        }
        let input = self.input.as_ref().expect("input set above");
        if let Some(copy) = &input.copy {
            unsafe { self.context.CopyResource(copy, bgra) };
        }
        let input_view = Some(input.view.clone());
        let (tex, out_view) = &self.outputs[self.next];
        self.next = (self.next + 1) % RING;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(input_view),
            ..Default::default()
        };
        let res = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                out_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        res.ctx("VideoProcessorBlt")?;
        Ok(tex.clone())
    }

    fn input_for(&self, bgra: &ID3D11Texture2D) -> Result<Input, MediaError> {
        if let Ok(view) = self.input_view(bgra) {
            return Ok(Input {
                source: bgra.clone(),
                view,
                copy: None,
            });
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { bgra.GetDesc(&mut desc) };
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.SampleDesc = DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        };
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = 0;
        let copy = create_texture(&self.device, &desc)?;
        let view = self.input_view(&copy)?;
        Ok(Input {
            source: bgra.clone(),
            view,
            copy: Some(copy),
        })
    }

    fn input_view(
        &self,
        tex: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, MediaError> {
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                tex,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )
        }
        .ctx("CreateVideoProcessorInputView")?;
        Ok(view.expect("no input view"))
    }
}
