//! DXGI Desktop Duplication capture with the mouse pointer drawn into the image.
use crate::encode::create_texture;
use crate::{desktop_outputs, device_luid, same_luid, Ctx, Gpu, MediaError};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ_WRITE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};

/// Interval between attempts to recreate a lost duplication.
pub const RECREATE_INTERVAL: Duration = Duration::from_millis(200);

pub enum CaptureResult {
    /// The desktop image with the pointer drawn in (BGRA, desktop size). This is the
    /// capturer's internal copy: it is overwritten by the next `next_frame`, so
    /// convert/encode it before calling again.
    Frame(ID3D11Texture2D),
    /// Nothing changed within the timeout (also returned while a lost duplication
    /// cannot be recreated yet).
    NoChange,
    /// The duplication was lost (`DXGI_ERROR_ACCESS_LOST`: mode change, secure
    /// desktop, display sleep...) and has been recreated; the desktop is now
    /// `width`x`height`. A full `Frame` follows.
    Recreated { width: u32, height: u32 },
}

#[derive(Default)]
struct Pointer {
    shape: Vec<u8>,
    info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    x: i32,
    y: i32,
    visible: bool,
}

/// Captures one display. `Send` (see the crate-level threading rule).
pub struct Capturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    luid: LUID,
    display_index: u32,
    /// Device name of the output last opened (e.g. `\\.\DISPLAY1`).
    device_name: String,
    dup: Option<IDXGIOutputDuplication>,
    size: (u32, u32),
    /// Output position on the virtual desktop: (x, y, width, height).
    desktop_rect: (i32, i32, i32, i32),
    /// Last desktop image without the pointer.
    desktop: Option<ID3D11Texture2D>,
    /// `desktop` + pointer; what `Frame` hands out.
    out: Option<ID3D11Texture2D>,
    have_image: bool,
    pointer: Pointer,
    /// CPU-accessible scratch for drawing the pointer, with its size.
    scratch: Option<(ID3D11Texture2D, u32, u32)>,
    last_attempt: Option<Instant>,
}

// SAFETY: see the crate-level threading rule (multithread-protected device).
unsafe impl Send for Capturer {}

impl Capturer {
    /// Starts duplicating desktop output `display_index` (same numbering as
    /// [`Gpu::for_output`]). If that output is not on `gpu`'s adapter, the first
    /// output that is gets captured instead (logged).
    pub fn new(gpu: &Gpu, display_index: u32) -> Result<Capturer, MediaError> {
        let mut cap = Capturer {
            device: gpu.device.clone(),
            context: gpu.context.clone(),
            luid: device_luid(&gpu.device)?,
            display_index,
            device_name: String::new(),
            dup: None,
            size: (0, 0),
            desktop_rect: (0, 0, 0, 0),
            desktop: None,
            out: None,
            have_image: false,
            pointer: Pointer::default(),
            scratch: None,
            last_attempt: None,
        };
        cap.open()?;
        Ok(cap)
    }

    /// Current desktop size.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Where the captured output sits on the virtual desktop, `(x, y, width,
    /// height)` in desktop coordinates (`DXGI_OUTPUT_DESC::DesktopCoordinates`, as
    /// of the last (re)creation; re-read it after `Recreated`).
    pub fn desktop_rect(&self) -> (i32, i32, i32, i32) {
        self.desktop_rect
    }

    /// Device name of the output being captured (as of the last (re)creation; the
    /// recreate after `Recreated` reopens by `display_index`, which may name
    /// another output after a hot-plug: compare after `Recreated`).
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Waits up to `timeout_ms` for a desktop or pointer update. Never fails because
    /// the duplication was lost: it is recreated (attempts every
    /// [`RECREATE_INTERVAL`]) and `Recreated` is reported.
    pub fn next_frame(&mut self, timeout_ms: u32) -> Result<CaptureResult, MediaError> {
        let Some(dup) = self.dup.clone() else {
            return self.try_recreate(timeout_ms);
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(CaptureResult::NoChange),
            Err(e)
                if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET =>
            {
                return Err(MediaError::Win {
                    context: "AcquireNextFrame",
                    source: e,
                });
            }
            Err(_) => {
                // ACCESS_LOST and friends: start over.
                self.lose();
                return self.try_recreate(timeout_ms);
            }
        }
        let result = self.process(&dup, &info, resource);
        unsafe { _ = dup.ReleaseFrame() };
        match result? {
            Some(r) => Ok(r),
            None => {
                // The desktop changed size under us without ACCESS_LOST.
                self.lose();
                self.try_recreate(timeout_ms)
            }
        }
    }

    /// `Ok(None)` = the frame no longer matches our size (mode change).
    fn process(
        &mut self,
        dup: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
    ) -> Result<Option<CaptureResult>, MediaError> {
        let (Some(desktop), Some(out)) = (self.desktop.clone(), self.out.clone()) else {
            return Ok(None);
        };
        let mut changed = false;
        if info.LastPresentTime != 0 {
            if let Some(resource) = resource {
                let tex: ID3D11Texture2D = resource.cast().ctx("desktop resource as texture")?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut desc) };
                if (desc.Width, desc.Height) != self.size {
                    return Ok(None);
                }
                unsafe { self.context.CopyResource(&desktop, &tex) };
                self.have_image = true;
                changed = true;
            }
        }
        if info.LastMouseUpdateTime != 0 {
            self.pointer.x = info.PointerPosition.Position.x;
            self.pointer.y = info.PointerPosition.Position.y;
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
            changed = true;
        }
        if info.PointerShapeBufferSize > 0 {
            let mut shape = vec![0u8; info.PointerShapeBufferSize as usize];
            let mut needed = 0;
            let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let got = unsafe {
                dup.GetFramePointerShape(
                    shape.len() as u32,
                    shape.as_mut_ptr() as *mut _,
                    &mut needed,
                    &mut shape_info,
                )
            };
            if got.is_ok() {
                self.pointer.shape = shape;
                self.pointer.info = shape_info;
                changed = true;
            }
        }
        if !self.have_image || !changed {
            return Ok(Some(CaptureResult::NoChange));
        }
        unsafe { self.context.CopyResource(&out, &desktop) };
        self.draw_pointer(&out)?;
        Ok(Some(CaptureResult::Frame(out)))
    }

    fn draw_pointer(&mut self, out: &ID3D11Texture2D) -> Result<(), MediaError> {
        let p = &self.pointer;
        if !p.visible || p.shape.is_empty() {
            return Ok(());
        }
        let (sw, sh) = shape_size(&p.info);
        let (w, h) = (self.size.0 as i64, self.size.1 as i64);
        let x0 = (p.x as i64).max(0);
        let y0 = (p.y as i64).max(0);
        let x1 = (p.x as i64 + sw as i64).min(w);
        let y1 = (p.y as i64 + sh as i64).min(h);
        if x0 >= x1 || y0 >= y1 {
            return Ok(());
        }
        let (rw, rh) = ((x1 - x0) as u32, (y1 - y0) as u32);
        let scratch = match &self.scratch {
            Some((t, sw, sh)) if *sw >= rw && *sh >= rh => t.clone(),
            _ => {
                let side_w = rw.max(64);
                let side_h = rh.max(64);
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: side_w,
                    Height: side_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
                    MiscFlags: 0,
                };
                let t = create_texture(&self.device, &desc)?;
                self.scratch = Some((t.clone(), side_w, side_h));
                t
            }
        };
        let region = D3D11_BOX {
            left: x0 as u32,
            top: y0 as u32,
            front: 0,
            right: x1 as u32,
            bottom: y1 as u32,
            back: 1,
        };
        let p = &self.pointer;
        unsafe {
            self.context
                .CopySubresourceRegion(&scratch, 0, 0, 0, 0, out, 0, Some(&region));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&scratch, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut mapped))
                .ctx("Map(pointer scratch)")?;
            let pitch = mapped.RowPitch as usize;
            let dst = std::slice::from_raw_parts_mut(mapped.pData as *mut u8, pitch * rh as usize);
            blend_pointer(
                dst,
                pitch,
                rw,
                rh,
                &p.shape,
                &p.info,
                (x0 - p.x as i64) as u32,
                (y0 - p.y as i64) as u32,
            );
            self.context.Unmap(&scratch, 0);
            let back = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: rw,
                bottom: rh,
                back: 1,
            };
            self.context.CopySubresourceRegion(
                out,
                0,
                x0 as u32,
                y0 as u32,
                0,
                &scratch,
                0,
                Some(&back),
            );
        }
        Ok(())
    }

    /// Drops the duplication as if `DXGI_ERROR_ACCESS_LOST` had been returned, so
    /// the next `next_frame` exercises the recreate path (for tests).
    #[doc(hidden)]
    pub fn simulate_access_lost(&mut self) {
        self.lose();
    }

    fn lose(&mut self) {
        self.dup = None;
        self.have_image = false;
    }

    /// One recreate attempt if the last was at least `RECREATE_INTERVAL` ago,
    /// otherwise waits (bounded by `timeout_ms`) for the next slot.
    fn try_recreate(&mut self, timeout_ms: u32) -> Result<CaptureResult, MediaError> {
        if let Some(last) = self.last_attempt {
            let due = last + RECREATE_INTERVAL;
            let now = Instant::now();
            if due > now {
                std::thread::sleep((due - now).min(Duration::from_millis(timeout_ms as u64)));
                if Instant::now() < due {
                    return Ok(CaptureResult::NoChange);
                }
            }
        }
        self.last_attempt = Some(Instant::now());
        match self.open() {
            Ok(()) => {
                eprintln!(
                    "media: desktop duplication recreated ({}x{})",
                    self.size.0, self.size.1
                );
                Ok(CaptureResult::Recreated {
                    width: self.size.0,
                    height: self.size.1,
                })
            }
            Err(MediaError::Win { source, .. })
                if source.code() == DXGI_ERROR_DEVICE_REMOVED
                    || source.code() == DXGI_ERROR_DEVICE_RESET =>
            {
                Err(MediaError::Win {
                    context: "recreate duplication",
                    source,
                })
            }
            Err(_) => Ok(CaptureResult::NoChange),
        }
    }

    /// (Re)creates the duplication and the internal textures, first moving this
    /// thread onto the input desktop (`desktop::follow_input_desktop`), so a
    /// desktop switch (ACCESS_LOST -> recreate) continues on the new desktop.
    fn open(&mut self) -> Result<(), MediaError> {
        self.dup = None;
        let outputs = desktop_outputs()?;
        let entry = match outputs.get(self.display_index as usize) {
            Some(e) if same_luid(e.adapter_desc.AdapterLuid, self.luid) => e,
            _ => {
                let e = outputs
                    .iter()
                    .find(|e| same_luid(e.adapter_desc.AdapterLuid, self.luid))
                    .ok_or(MediaError::NoOutput(self.display_index))?;
                eprintln!(
                    "media: display {} is not on the capture adapter; capturing {} instead",
                    self.display_index,
                    e.device_name()
                );
                e
            }
        };
        // Duplicate the desktop that receives input (Default, or Winlogon for the
        // lock screen / UAC prompt): DuplicateOutput works on this thread's
        // desktop. Capture threads own no windows, so the switch is allowed.
        if let Err(e) = desktop::follow_input_desktop() {
            eprintln!("media: cannot follow the input desktop: {e}");
        }
        let dup = unsafe { entry.output.DuplicateOutput(&self.device) }.ctx("DuplicateOutput")?;
        let desc = unsafe { dup.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        if size != self.size || self.desktop.is_none() {
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            self.desktop = Some(create_texture(&self.device, &tex_desc)?);
            self.out = Some(create_texture(&self.device, &tex_desc)?);
            self.size = size;
        }
        let r = entry.output_desc.DesktopCoordinates;
        self.desktop_rect = (r.left, r.top, r.right - r.left, r.bottom - r.top);
        self.device_name = entry.device_name();
        self.dup = Some(dup);
        self.have_image = false;
        Ok(())
    }
}

/// Visible pointer size in pixels (a monochrome shape stores AND and XOR masks
/// stacked, so its buffer is twice as tall).
fn shape_size(info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO) -> (u32, u32) {
    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        (info.Width, info.Height / 2)
    } else {
        (info.Width, info.Height)
    }
}

/// Draws the visible part of a pointer shape onto a BGRA region. `dst` is `rw`x`rh`
/// pixels with `dst_pitch` bytes per row; (`sx0`, `sy0`) is the shape pixel that
/// lands on the region's top-left.
#[allow(clippy::too_many_arguments)]
fn blend_pointer(
    dst: &mut [u8],
    dst_pitch: usize,
    rw: u32,
    rh: u32,
    shape: &[u8],
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    sx0: u32,
    sy0: u32,
) {
    let (_, sh) = shape_size(info);
    let pitch = info.Pitch as usize;
    for row in 0..rh as usize {
        let sy = sy0 as usize + row;
        for col in 0..rw as usize {
            let sx = sx0 as usize + col;
            let d = row * dst_pitch + col * 4;
            let Some(px) = dst.get_mut(d..d + 4) else {
                continue;
            };
            if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                let s = sy * pitch + sx * 4;
                let Some(src) = shape.get(s..s + 4) else {
                    continue;
                };
                let a = src[3] as u32;
                for c in 0..3 {
                    px[c] = ((src[c] as u32 * a + px[c] as u32 * (255 - a) + 127) / 255) as u8;
                }
                px[3] = 255;
            } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                let s = sy * pitch + sx * 4;
                let Some(src) = shape.get(s..s + 4) else {
                    continue;
                };
                if src[3] == 0 {
                    px[..3].copy_from_slice(&src[..3]);
                } else {
                    for c in 0..3 {
                        px[c] ^= src[c];
                    }
                }
                px[3] = 255;
            } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
                let bit = 0x80u8 >> (sx % 8);
                let and = shape
                    .get(sy * pitch + sx / 8)
                    .map_or(1, |b| (b & bit != 0) as u8);
                let xor = shape
                    .get((sy + sh as usize) * pitch + sx / 8)
                    .map_or(0, |b| (b & bit != 0) as u8);
                let and_mask = if and == 1 { 0xff } else { 0 };
                let xor_mask = if xor == 1 { 0xff } else { 0 };
                for c in px.iter_mut().take(3) {
                    *c = (*c & and_mask) ^ xor_mask;
                }
                px[3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(kind: u32, w: u32, h: u32, pitch: u32) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind,
            Width: w,
            Height: h,
            Pitch: pitch,
            ..Default::default()
        }
    }

    #[test]
    fn color_pointer_alpha_blends() {
        // 2x1 shape: opaque blue, then fully transparent.
        let shape = [255, 0, 0, 255, 0, 255, 0, 0];
        let mut dst = [10, 20, 30, 255, 10, 20, 30, 255];
        blend_pointer(&mut dst, 8, 2, 1, &shape, &info(2, 2, 1, 8), 0, 0);
        assert_eq!(dst, [255, 0, 0, 255, 10, 20, 30, 255]);
    }

    #[test]
    fn color_pointer_respects_offset_into_shape() {
        // Region starts at shape pixel (1, 0): only the transparent pixel lands.
        let shape = [255, 0, 0, 255, 0, 255, 0, 0];
        let mut dst = [10, 20, 30, 255];
        blend_pointer(&mut dst, 4, 1, 1, &shape, &info(2, 2, 1, 8), 1, 0);
        assert_eq!(dst, [10, 20, 30, 255]);
    }

    #[test]
    fn monochrome_pointer_and_xor() {
        // 4x1 pointer, pitch 1: AND row then XOR row. Pixels: (and,xor) =
        // (0,0) black, (0,1) white, (1,0) screen, (1,1) inverted screen.
        let shape = [0b0011_0000, 0b0101_0000];
        let mut dst = [100u8, 100, 100, 255].repeat(4);
        blend_pointer(&mut dst, 16, 4, 1, &shape, &info(1, 4, 2, 1), 0, 0);
        assert_eq!(&dst[0..3], &[0, 0, 0]);
        assert_eq!(&dst[4..7], &[255, 255, 255]);
        assert_eq!(&dst[8..11], &[100, 100, 100]);
        assert_eq!(&dst[12..15], &[155, 155, 155]);
    }

    #[test]
    fn masked_color_replaces_or_xors() {
        let shape = [1, 2, 3, 0, 0xff, 0xff, 0xff, 0xff];
        let mut dst = [100u8, 100, 100, 255].repeat(2);
        blend_pointer(&mut dst, 8, 2, 1, &shape, &info(4, 2, 1, 8), 0, 0);
        assert_eq!(&dst[0..3], &[1, 2, 3]);
        assert_eq!(&dst[4..7], &[155, 155, 155]);
    }
}
