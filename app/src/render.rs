//! NV12 -> RGB drawing with a wgpu paint callback. The colour constants are shared
//! by the CPU reference [`nv12_to_rgb`] (unit-tested) and the WGSL shader (built
//! with `format!`), so the two cannot drift apart.
use eframe::egui;
use egui_wgpu::wgpu;
use media::Nv12Frame;
use std::collections::HashMap;
use std::sync::Arc;

// BT.709 limited range -> RGB.
pub const Y_OFFSET: f32 = 16.0 / 255.0;
pub const Y_SCALE: f32 = 1.164383;
pub const C_OFFSET: f32 = 0.5;
pub const R_V: f32 = 1.792741;
pub const G_U: f32 = 0.213249;
pub const G_V: f32 = 0.532909;
pub const B_U: f32 = 2.112402;

/// CPU version of the shader's colour conversion (8-bit in, 8-bit out).
#[cfg_attr(not(test), allow(dead_code))]
pub fn nv12_to_rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let yf = (y as f32 / 255.0 - Y_OFFSET) * Y_SCALE;
    let uf = u as f32 / 255.0 - C_OFFSET;
    let vf = v as f32 / 255.0 - C_OFFSET;
    let r = yf + R_V * vf;
    let g = yf - G_U * uf - G_V * vf;
    let b = yf + B_U * uf;
    let q = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    [q(r), q(g), q(b)]
}

/// The WGSL program. `srgb_target`: the surface applies sRGB encoding itself, so
/// the shader must output linear values.
pub fn shader_source(srgb_target: bool) -> String {
    format!(
        r#"
@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

struct VOut {{
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {{
    var p = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    let xy = p[i];
    var o: VOut;
    o.pos = vec4<f32>(xy, 0.0, 1.0);
    o.uv = vec2<f32>((xy.x + 1.0) * 0.5, (1.0 - xy.y) * 0.5);
    return o;
}}

fn to_linear(c: vec3<f32>) -> vec3<f32> {{
    let lo = c / 12.92;
    let hi = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {{
    let yy = textureSample(y_tex, samp, in.uv).r;
    let c = textureSample(uv_tex, samp, in.uv).rg;
    let y = (yy - {y_off:?}) * {y_scale:?};
    let u = c.r - {c_off:?};
    let v = c.g - {c_off:?};
    var rgb = clamp(vec3<f32>(
        y + {r_v:?} * v,
        y - {g_u:?} * u - {g_v:?} * v,
        y + {b_u:?} * u,
    ), vec3<f32>(0.0), vec3<f32>(1.0));
    if ({srgb}) {{
        rgb = to_linear(rgb);
    }}
    return vec4<f32>(rgb, 1.0);
}}
"#,
        y_off = Y_OFFSET,
        y_scale = Y_SCALE,
        c_off = C_OFFSET,
        r_v = R_V,
        g_u = G_U,
        g_v = G_V,
        b_u = B_U,
        srgb = srgb_target,
    )
}

/// GPU objects of one session's picture.
struct VideoTex {
    size: (u32, u32),
    y: wgpu::Texture,
    uv: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    /// The frame last uploaded (by pointer), so UI-only repaints skip the upload.
    uploaded: Option<Arc<Nv12Frame>>,
}

/// Shared pipeline plus per-session textures, kept in egui-wgpu's callback resources.
pub struct VideoResources {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    sessions: HashMap<u64, VideoTex>,
}

/// Registers the pipeline with the renderer. Call once at startup.
pub fn init(rs: &egui_wgpu::RenderState) {
    let device = &rs.device;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nv12"),
        source: wgpu::ShaderSource::Wgsl(shader_source(rs.target_format.is_srgb()).into()),
    });
    let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nv12"),
        entries: &[
            tex_entry(0),
            tex_entry(1),
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("nv12"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nv12"),
        layout: Some(&pl),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: rs.target_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("nv12"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    rs.renderer
        .write()
        .callback_resources
        .insert(VideoResources {
            pipeline,
            layout,
            sampler,
            sessions: HashMap::new(),
        });
}

/// Frees one session's textures (window closed).
pub fn forget(rs: &egui_wgpu::RenderState, session: u64) {
    if let Some(r) = rs
        .renderer
        .write()
        .callback_resources
        .get_mut::<VideoResources>()
    {
        r.sessions.remove(&session);
    }
}

/// Paints `frame` into the callback's rect (the caller computes a letterboxed rect).
pub struct VideoCallback {
    pub session: u64,
    pub frame: Arc<Nv12Frame>,
}

impl VideoCallback {
    pub fn paint_callback(
        rect: egui::Rect,
        session: u64,
        frame: Arc<Nv12Frame>,
    ) -> egui::PaintCallback {
        egui_wgpu::Callback::new_paint_callback(rect, VideoCallback { session, frame })
    }
}

fn make_tex(
    device: &wgpu::Device,
    label: &str,
    w: u32,
    h: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(queue: &wgpu::Queue, tex: &wgpu::Texture, data: &[u8], stride: u32, w: u32, h: u32) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
}

/// Plane sizes, or `None` if the buffers are too small for the stated layout.
fn plane_sizes(f: &Nv12Frame) -> Option<((u32, u32), (u32, u32))> {
    let (w, h, s) = (f.width, f.height, f.stride as usize);
    let (cw, ch) = (w.div_ceil(2), h / 2);
    if w == 0 || h < 2 || s < (w as usize).max(cw as usize * 2) {
        return None;
    }
    let need = |rows: u32, row_bytes: usize| (rows as usize - 1) * s + row_bytes;
    if f.y.len() < need(h, w as usize) || f.uv.len() < need(ch, cw as usize * 2) {
        return None;
    }
    Some(((w, h), (cw, ch)))
}

impl egui_wgpu::CallbackTrait for VideoCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(res) = resources.get_mut::<VideoResources>() else {
            return Vec::new();
        };
        let f = &self.frame;
        let Some(((w, h), (cw, ch))) = plane_sizes(f) else {
            return Vec::new();
        };
        let stale = res
            .sessions
            .get(&self.session)
            .is_none_or(|t| t.size != (w, h));
        if stale {
            // Recreated only when the picture size changes.
            let y = make_tex(device, "nv12-y", w, h, wgpu::TextureFormat::R8Unorm);
            let uv = make_tex(device, "nv12-uv", cw, ch, wgpu::TextureFormat::Rg8Unorm);
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nv12"),
                layout: &res.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &y.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &uv.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&res.sampler),
                    },
                ],
            });
            res.sessions.insert(
                self.session,
                VideoTex {
                    size: (w, h),
                    y,
                    uv,
                    bind_group,
                    uploaded: None,
                },
            );
        }
        let t = res.sessions.get_mut(&self.session).expect("inserted above");
        if !t.uploaded.as_ref().is_some_and(|u| Arc::ptr_eq(u, f)) {
            write_plane(queue, &t.y, &f.y, f.stride, w, h);
            write_plane(queue, &t.uv, &f.uv, f.stride, cw, ch);
            t.uploaded = Some(f.clone());
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(res) = resources.get::<VideoResources>() else {
            return;
        };
        let Some(t) = res.sessions.get(&self.session) else {
            return;
        };
        pass.set_pipeline(&res.pipeline);
        pass.set_bind_group(0, &t.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// The largest rect with the picture's aspect ratio centred in `avail`.
pub fn letterbox(avail: egui::Rect, w: u32, h: u32) -> egui::Rect {
    if w == 0 || h == 0 || avail.width() <= 0.0 || avail.height() <= 0.0 {
        return avail;
    }
    let scale = (avail.width() / w as f32).min(avail.height() / h as f32);
    egui::Rect::from_center_size(
        avail.center(),
        egui::vec2(w as f32 * scale, h as f32 * scale),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt709_limited_red() {
        let [r, g, b] = nv12_to_rgb(63, 102, 240);
        assert!(r >= 252, "r = {r}");
        assert!(g <= 3, "g = {g}");
        assert!(b <= 3, "b = {b}");
    }

    #[test]
    fn bt709_limited_black_and_white() {
        assert!(nv12_to_rgb(16, 128, 128).iter().all(|&c| c <= 2));
        assert!(nv12_to_rgb(235, 128, 128).iter().all(|&c| c >= 253));
    }

    #[test]
    fn shader_embeds_the_same_constants() {
        let src = shader_source(false);
        for c in [Y_OFFSET, Y_SCALE, R_V, G_U, G_V, B_U] {
            assert!(src.contains(&format!("{c:?}")), "missing {c:?}");
        }
    }

    #[test]
    fn letterbox_keeps_aspect() {
        let r = letterbox(
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(2000.0, 1080.0)),
            1920,
            1080,
        );
        assert_eq!(r.height(), 1080.0);
        assert_eq!(r.width(), 1920.0);
        assert_eq!(r.min.x, 40.0);
    }
}
