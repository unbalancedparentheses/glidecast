//! Drawing: the desktop as one texture on a quad, the bar as another. Decoded pictures go
//! into the desktop texture; zooming and panning just move the quad.
//!
//! Zoomed out (5120 px into a laptop window) each screen pixel averages the desktop pixels
//! under it, a grid of up to 6x6 samples, instead of picking one and shimmering as the picture
//! moves. Enlarged, pixels stay crisp (nearest); in between, linear.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use glidecast_proto::tiles::Grid;

use crate::decode::{Nv12, Picture};
/// A rectangle of the desktop texture, in pixels.
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

const SHADER: &str = r"
struct U { rect: vec4<f32>, step: vec2<f32>, taps: i32, bright: f32 };
@group(0) @binding(0) var<uniform> u: U;
@group(0) @binding(1) var t: texture_2d<f32>;
@group(0) @binding(2) var s: sampler;

struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };

@vertex fn vmain(@builtin(vertex_index) vid: u32) -> V {
    let c = vec2<f32>(f32(vid & 1u), f32(vid >> 1u));
    var o: V;
    o.pos = vec4<f32>(mix(u.rect.x, u.rect.z, c.x), mix(u.rect.y, u.rect.w, c.y), 0.0, 1.0);
    o.uv = c;
    return o;
}

@fragment fn fmain(i: V) -> @location(0) vec4<f32> {
    let n = u.taps;
    if n <= 1 {
        return vec4<f32>(textureSampleLevel(t, s, i.uv, 0.0).rgb * u.bright, 1.0);
    }
    var acc = vec3<f32>(0.0);
    for (var a = 0; a < n; a++) {
        for (var b = 0; b < n; b++) {
            let off = (vec2<f32>(f32(a), f32(b)) + 0.5) / f32(n) - 0.5;
            acc += textureSampleLevel(t, s, i.uv + off * u.step, 0.0).rgb;
        }
    }
    return vec4<f32>(acc / f32(n * n) * u.bright, 1.0);
}
";

/// Video pictures: NV12 (a luma texture, a half-size chroma one) to RGB, drawn into the
/// desktop texture, which the quad above then shows like any other.
const YUV_SHADER: &str = r"
struct C { r: vec4<f32>, g: vec4<f32>, b: vec4<f32> };
@group(0) @binding(0) var<uniform> c: C;
@group(0) @binding(1) var ty: texture_2d<f32>;
@group(0) @binding(2) var tuv: texture_2d<f32>;
@group(0) @binding(3) var s: sampler;

struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };

@vertex fn vmain(@builtin(vertex_index) vid: u32) -> V {
    // One triangle covering the target.
    let p = vec2<f32>(f32((vid << 1u) & 2u), f32(vid & 2u));
    var o: V;
    o.pos = vec4<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
    o.uv = p;
    return o;
}

@fragment fn fmain(i: V) -> @location(0) vec4<f32> {
    // Sampled, not loaded: the picture may be scaled into its part of the desktop (a
    // viewport sent at fewer pixels); at 1:1 a sample at a pixel's centre is that pixel.
    let y = textureSampleLevel(ty, s, i.uv, 0.0).r;
    let uv = textureSampleLevel(tuv, s, i.uv, 0.0).rg;
    let v = vec4<f32>(y, uv.x, uv.y, 1.0);
    return vec4<f32>(dot(c.r, v), dot(c.g, v), dot(c.b, v), 1.0);
}
";

/// Rows of the YUV → RGB matrix: rgb = M · (y, u, v, 1), texture values in 0..=1.
pub fn yuv_matrix(full_range: bool, bt601: bool) -> [[f32; 4]; 3] {
    let (kr_v, kg_u, kg_v, kb_u) = if bt601 {
        (1.402, -0.344136, -0.714136, 1.772)
    } else {
        (1.5748, -0.187324, -0.468124, 1.8556)
    };
    // Y' = ys·y + yo; C = cs·c + co.
    let (ys, yo, cs) = if full_range {
        (1.0, 0.0, 1.0)
    } else {
        (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0)
    };
    let co = -cs * 128.0 / 255.0;
    let row = |ku: f64, kv: f64| {
        [
            ys as f32,
            (ku * cs) as f32,
            (kv * cs) as f32,
            (yo + ku * co + kv * co) as f32,
        ]
    };
    [row(0.0, kr_v), row(kg_u, kg_v), row(kb_u, 0.0)]
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    rect: [f32; 4],
    step: [f32; 2],
    taps: i32,
    /// Multiplies the colour: 1, or less to dim (the desktop while reconnecting).
    bright: f32,
}

/// Where and how to draw one quad: its corners in normalised device coordinates (left, top,
/// right, bottom), texture-space distance between samples, samples per axis, and nearest
/// (crisp) sampling or linear.
#[derive(Clone, Copy)]
pub struct Draw {
    pub rect: [f32; 4],
    pub step: [f32; 2],
    pub taps: i32,
    pub nearest: bool,
    /// 1 as it is, less to dim it.
    pub bright: f32,
}

struct Quad {
    texture: wgpu::Texture,
    size: (u32, u32),
    linear: wgpu::BindGroup,
    nearest: wgpu::BindGroup,
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    linear: wgpu::Sampler,
    nearest: wgpu::Sampler,
    desk_uniforms: wgpu::Buffer,
    bar_uniforms: wgpu::Buffer,
    desk: Option<Quad>,
    bar: Option<Quad>,
    overlay: Option<Quad>,
    overlay_uniforms: wgpu::Buffer,
    /// Typing prediction's characters (predict.rs), and where they go this frame.
    predict: Option<Quad>,
    predict_uniforms: wgpu::Buffer,
    pub predict_draw: Option<Draw>,
    yuv: Yuv,
    /// Lossless tiles (tiles.rs): their pipeline, and textures once tiles come.
    tiles: TileLayer,
    /// macOS: the window's CAMetalLayer, whose drawables we acquire and present ourselves
    /// (wgpu configures it), to learn when each frame reached the screen.
    #[cfg(target_os = "macos")]
    layer: Option<objc2::rc::Retained<objc2_quartz_core::CAMetalLayer>>,
}

/// When a presented frame was on the screen (`stats::now_us`), 0 until then (or if it never
/// was). Filled in by the system after the fact; macOS only.
pub type Glass = Arc<std::sync::atomic::AtomicU64>;

/// The video path's pipeline, and its textures once a picture has come.
struct Yuv {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
    planes: Option<Planes>,
}

struct Planes {
    size: (u32, u32),
    y: wgpu::Texture,
    uv: wgpu::Texture,
    group: wgpu::BindGroup,
}

/// Lossless tiles over the desktop texture: where the mask (a texel per 64×64 tile) is set,
/// the tile texture's pixel, exactly (both are desktop-sized: no scaling, no filtering).
const TILES_SHADER: &str = r#"
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var mask: texture_2d<f32>;

@vertex fn vmain(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
    let x = f32((vid & 1u) << 2u) - 1.0;
    let y = f32((vid & 2u) << 1u) - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment fn fmain(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<i32>(pos.xy);
    if textureLoad(mask, p / 64, 0).r < 0.5 {
        discard;
    }
    return vec4<f32>(textureLoad(tex, p, 0).rgb, 1.0);
}
"#;

/// The lossless tiles' pipeline and, once they come, a desktop-sized texture of their pixels
/// and a mask of which are shown.
struct TileLayer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    /// Pixels, mask, their bind group, the grid they are for.
    textures: Option<(wgpu::Texture, wgpu::Texture, wgpu::BindGroup, Grid)>,
    /// Some tile is shown: blending is worth doing.
    any: bool,
    /// Copies of the pixels for the workspaces left (feature::STASH), by slot.
    stashes: Vec<Option<wgpu::Texture>>,
}

/// The texture format of the lossless tiles and the bar.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

impl Renderer {
    /// `low_latency`: present as soon as a frame is drawn (Mailbox, else Immediate) rather
    /// than queue it for the next refresh; for video, where every millisecond is measured.
    pub fn new(event_loop: &ActiveEventLoop, window: Arc<Window>, low_latency: bool) -> Self {
        let display = Box::new(event_loop.owned_display_handle());
        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_with_display_handle_from_env(display),
        );
        let surface = instance
            .create_surface(window.clone())
            .expect("a surface for the window");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .expect("a GPU adapter");
        // The adapter's own limits: a 5120-wide desktop is past the downlevel defaults.
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .expect("a GPU device");

        let caps = surface.get_capabilities(&adapter);
        // A plain (not sRGB-encoding) target: the desktop's bytes go to the screen as they
        // are, and the compositor is told they are sRGB below. Averaging happens on the
        // encoded values, as the desktop's own scaler would.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let color_space = if caps
            .color_spaces(format)
            .contains(wgpu::SurfaceColorSpaces::SRGB)
        {
            // On a wide-gamut Mac display, untagged colours would be shown oversaturated.
            wgpu::SurfaceColorSpace::Srgb
        } else {
            wgpu::SurfaceColorSpace::Auto
        };
        let present_mode = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
            .into_iter()
            .find(|m| low_latency && caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::AutoVsync);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("quad"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty,
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(
                    1,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(
                    2,
                    wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                ),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("quad"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vmain"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fmain"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let uniforms = || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: size_of::<Uniforms>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let yuv = Yuv::new(&device);
        #[cfg(target_os = "macos")]
        let layer = unsafe { surface.as_hal::<wgpu::hal::api::Metal>() }
            .map(|s| s.render_layer().lock().clone());
        Renderer {
            #[cfg(target_os = "macos")]
            layer,
            overlay: None,
            overlay_uniforms: uniforms(),
            predict: None,
            predict_uniforms: uniforms(),
            predict_draw: None,
            yuv,
            tiles: TileLayer::new(&device),
            linear: sampler(wgpu::FilterMode::Linear),
            nearest: sampler(wgpu::FilterMode::Nearest),
            desk_uniforms: uniforms(),
            bar_uniforms: uniforms(),
            surface,
            device,
            queue,
            config,
            pipeline,
            layout,
            desk: None,
            bar: None,
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        (self.config.width, self.config.height) = (width, height);
        self.surface.configure(&self.device, &self.config);
    }

    fn quad(&self, size: (u32, u32), uniforms: &wgpu::Buffer) -> Quad {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: size.0.max(1),
                height: size.1.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let group = |sampler| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniforms.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            })
        };
        Quad {
            linear: group(&self.linear),
            nearest: group(&self.nearest),
            texture,
            size,
        }
    }

    fn write(&self, texture: &wgpu::Texture, a: Area, data: &[u8]) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: a.x as u32,
                    y: a.y as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(a.w as u32 * 4),
                rows_per_image: Some(a.h as u32),
            },
            wgpu::Extent3d {
                width: a.w as u32,
                height: a.h as u32,
                depth_or_array_layers: 1,
            },
        );
    }

    /// A new desktop texture, black (the shader makes it opaque) until pixels arrive.
    pub fn set_desk_size(&mut self, width: usize, height: usize) {
        self.desk = Some(self.quad((width as u32, height as u32), &self.desk_uniforms));
    }

    /// The bar's freshly painted image.
    pub fn set_bar(&mut self, data: &[u8], size: (u32, u32)) {
        if self.bar.as_ref().is_none_or(|q| q.size != size) {
            self.bar = Some(self.quad(size, &self.bar_uniforms));
        }
        let a = Area {
            x: 0,
            y: 0,
            w: size.0 as usize,
            h: size.1 as usize,
        };
        self.write(&self.bar.as_ref().unwrap().texture, a, data);
    }

    /// A decoded video picture goes into `at` (x, y, w, h) of the desktop texture, converted
    /// to RGB on the GPU and scaled to fit: its planes read in place (an IOSurface, macOS) or
    /// uploaded first (NV12 in memory). The rest of the desktop keeps what it had.
    pub fn picture(&mut self, p: &Picture, at: [u32; 4]) {
        let (group, m) = match p {
            Picture::Memory(p) => (self.upload_planes(p), yuv_matrix(p.full_range, p.bt601)),
            #[cfg(target_os = "macos")]
            Picture::Surface(s) => match self.surface_group(s) {
                Some(g) => (g, yuv_matrix(true, false)),
                None => return,
            },
        };
        self.convert(&group, m, at);
    }

    /// NV12 in memory into the plane textures; their bind group.
    fn upload_planes(&mut self, p: &Nv12) -> wgpu::BindGroup {
        let size = (p.width, p.height);
        if self.yuv.planes.as_ref().is_none_or(|pl| pl.size != size) {
            self.yuv.planes = Some(self.yuv.planes(&self.device, size, &self.linear));
        }
        let pl = self.yuv.planes.as_ref().unwrap();
        let plane = |tex: &wgpu::Texture, (data, stride): (&[u8], usize), w: u32, h: u32| {
            self.queue.write_texture(
                tex.as_image_copy(),
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        };
        plane(&pl.y, p.y(), p.width, p.height);
        plane(&pl.uv, p.uv(), p.width.div_ceil(2), p.height.div_ceil(2));
        pl.group.clone()
    }

    /// An IOSurface's two planes as textures, with no copy: Metal textures over the
    /// surface's memory, wrapped for wgpu. Each keeps the pixel buffer alive (so VideoToolbox
    /// doesn't reuse it) until wgpu is done with it, after the GPU has read it.
    #[cfg(target_os = "macos")]
    fn surface_group(&mut self, s: &crate::vt::Surface) -> Option<wgpu::BindGroup> {
        use objc2_metal::{
            MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
        };
        use wgpu::hal::api::Metal;
        let surface = s.io_surface()?;
        let (w, h) = (s.width(), s.height());
        let hal_device = unsafe { self.device.as_hal::<Metal>() }?;
        let raw = hal_device.raw_device();
        let plane = |i: usize, (pw, ph): (u32, u32), mtl: MTLPixelFormat, format| {
            let desc = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    mtl,
                    pw as usize,
                    ph as usize,
                    false,
                )
            };
            desc.setUsage(MTLTextureUsage::ShaderRead);
            let tex = raw.newTextureWithDescriptor_iosurface_plane(&desc, &surface, i)?;
            let keep = s.retain();
            let hal = unsafe {
                wgpu::hal::metal::Device::texture_from_raw(
                    tex,
                    format,
                    MTLTextureType::Type2D,
                    1,
                    1,
                    wgpu::hal::CopyExtent {
                        width: pw,
                        height: ph,
                        depth: 1,
                    },
                    Some(Box::new(move || drop(keep))),
                )
            };
            let desc = wgpu::TextureDescriptor {
                label: Some("picture"),
                size: wgpu::Extent3d {
                    width: pw,
                    height: ph,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            };
            Some(unsafe {
                self.device.create_texture_from_hal::<Metal>(
                    hal,
                    &desc,
                    wgpu::TextureUses::RESOURCE,
                )
            })
        };
        let y = plane(
            0,
            (w, h),
            MTLPixelFormat::R8Unorm,
            wgpu::TextureFormat::R8Unorm,
        )?;
        let uv = plane(
            1,
            (w.div_ceil(2), h.div_ceil(2)),
            MTLPixelFormat::RG8Unorm,
            wgpu::TextureFormat::Rg8Unorm,
        )?;
        drop(hal_device);
        Some(self.yuv.group(&self.device, &y, &uv, &self.linear))
    }

    /// The picture's planes (in `group`) to RGB, into the desktop texture.
    fn convert(&mut self, group: &wgpu::BindGroup, m: [[f32; 4]; 3], at: [u32; 4]) {
        self.queue
            .write_buffer(&self.yuv.uniforms, 0, bytemuck::cast_slice(&m));
        let target = self
            .desk
            .as_ref()
            .unwrap()
            .texture
            .create_view(&Default::default());
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("yuv"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.yuv.pipeline);
            let (dw, dh) = self.desk.as_ref().map_or((1, 1), |q| q.size);
            let x = at[0].min(dw - 1);
            let y = at[1].min(dh - 1);
            let (w, h) = (at[2].clamp(1, dw - x), at[3].clamp(1, dh - y));
            pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0.0, 1.0);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
    }

    /// Lossless tiles' news (tiles.rs): new tiles' pixels and the mask, into their textures.
    /// True if anything changed (then [`Renderer::blend_tiles`]).
    pub fn tiles(&mut self, l: &mut crate::tiles::Lossless) -> bool {
        let g = l.grid;
        if self.tiles.textures.as_ref().is_none_or(|t| t.3 != g) {
            let tex = |w, h, format| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("tiles"),
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            };
            let pixels = tex(g.width, g.height, FORMAT);
            let mask = tex(g.cols, g.rows, wgpu::TextureFormat::R8Unorm);
            let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("tiles"),
                layout: &self.tiles.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &pixels.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &mask.create_view(&Default::default()),
                        ),
                    },
                ],
            });
            self.tiles.textures = Some((pixels, mask, group, g));
            self.tiles.stashes.clear();
            l.mask_dirty = true;
        }
        let changed = l.mask_dirty || !l.ops.is_empty();
        let (pixels, mask, ..) = self.tiles.textures.as_ref().unwrap();
        for op in l.ops.drain(..) {
            match op {
                crate::tiles::Op::Tile(i, px) => {
                    let [x, y, w, h] = g.rect(i).map(|v| v as usize);
                    self.write(pixels, Area { x, y, w, h }, px.as_slice());
                }
                // A scroll: the rows through a texture of their own (a texture can't be
                // copied onto itself), submitted now so the writes queued before it land
                // first and those after it, after.
                crate::tiles::Op::Copy(src, dst_y) => {
                    let size = wgpu::Extent3d {
                        width: src[2],
                        height: src[3],
                        depth_or_array_layers: 1,
                    };
                    if size.width == 0 || size.height == 0 {
                        continue;
                    }
                    let band = self.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("scroll"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: FORMAT,
                        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    let at = |texture, x, y| wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x, y, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    };
                    let mut enc = self.device.create_command_encoder(&Default::default());
                    enc.copy_texture_to_texture(at(pixels, src[0], src[1]), at(&band, 0, 0), size);
                    enc.copy_texture_to_texture(at(&band, 0, 0), at(pixels, src[0], dst_y), size);
                    self.queue.submit([enc.finish()]);
                }
                // A workspace left or come back to: the whole texture into its stash slot or
                // back, submitted now (in order with the writes, as a scroll).
                crate::tiles::Op::Save(slot) | crate::tiles::Op::Load(slot) => {
                    let size = wgpu::Extent3d {
                        width: g.width,
                        height: g.height,
                        depth_or_array_layers: 1,
                    };
                    if self.tiles.stashes.len() <= slot {
                        self.tiles.stashes.resize_with(slot + 1, || None);
                    }
                    let device = &self.device;
                    let kept = self.tiles.stashes[slot].get_or_insert_with(|| {
                        device.create_texture(&wgpu::TextureDescriptor {
                            label: Some("stash"),
                            size,
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: FORMAT,
                            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                            view_formats: &[],
                        })
                    });
                    let (from, to) = if matches!(op, crate::tiles::Op::Save(_)) {
                        (pixels, &*kept)
                    } else {
                        (&*kept, pixels)
                    };
                    let mut enc = self.device.create_command_encoder(&Default::default());
                    enc.copy_texture_to_texture(from.as_image_copy(), to.as_image_copy(), size);
                    self.queue.submit([enc.finish()]);
                }
            }
        }
        if l.mask_dirty {
            l.mask_dirty = false;
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: mask,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &l.mask,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(g.cols),
                    rows_per_image: Some(g.rows),
                },
                wgpu::Extent3d {
                    width: g.cols,
                    height: g.rows,
                    depth_or_array_layers: 1,
                },
            );
            self.tiles.any = l.mask.iter().any(|&m| m != 0);
        }
        changed
    }

    /// The tiles shown, drawn over the desktop texture (after video pictures went into it).
    pub fn blend_tiles(&mut self) {
        let (Some(desk), Some((_, _, group, g)), true) =
            (&self.desk, &self.tiles.textures, self.tiles.any)
        else {
            return;
        };
        if desk.size != (g.width, g.height) {
            return;
        }
        let target = desk.texture.create_view(&Default::default());
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("tiles"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.tiles.pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
    }

    /// The desktop texture as a PPM file (testing: GLIDECAST_DUMP).
    pub fn dump(&self, path: &str) -> Result<(), String> {
        let q = self.desk.as_ref().ok_or("no desktop yet")?;
        let (w, h) = q.size;
        let row = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dump"),
            size: u64::from(row * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            q.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([enc.finish()]);
        buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| e.to_string())?;
        let data = buf
            .slice(..)
            .get_mapped_range()
            .map_err(|e| e.to_string())?;
        let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
        for y in 0..h as usize {
            let r = &data[y * row as usize..][..w as usize * 4];
            ppm.extend(r.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]));
        }
        std::fs::write(path, ppm).map_err(|e| e.to_string())
    }

    /// The stats overlay's image, or None to hide it.
    pub fn set_overlay(&mut self, img: Option<(&[u8], (u32, u32))>) {
        let Some((data, size)) = img else {
            self.overlay = None;
            return;
        };
        if self.overlay.as_ref().is_none_or(|q| q.size != size) {
            self.overlay = Some(self.quad(size, &self.overlay_uniforms));
        }
        let a = Area {
            x: 0,
            y: 0,
            w: size.0 as usize,
            h: size.1 as usize,
        };
        self.write(&self.overlay.as_ref().unwrap().texture, a, data);
    }

    /// Typing prediction's image (a strip of predicted characters), or None.
    pub fn set_predict(&mut self, img: Option<(&[u8], (u32, u32))>) {
        let Some((data, size)) = img else {
            self.predict = None;
            self.predict_draw = None;
            return;
        };
        if self.predict.as_ref().is_none_or(|q| q.size != size) {
            self.predict = Some(self.quad(size, &self.predict_uniforms));
        }
        let a = Area {
            x: 0,
            y: 0,
            w: size.0 as usize,
            h: size.1 as usize,
        };
        self.write(&self.predict.as_ref().unwrap().texture, a, data);
    }

    /// The overlay's size in device pixels, if shown.
    pub fn overlay_size(&self) -> Option<(u32, u32)> {
        self.overlay.as_ref().map(|q| q.size)
    }

    /// Draw and present; on macOS, also when it reaches the screen.
    pub fn render(
        &mut self,
        desk: Draw,
        bar: Option<Draw>,
        overlay: Option<Draw>,
    ) -> Option<Glass> {
        #[cfg(target_os = "macos")]
        if self.layer.is_some() {
            return self.render_metal(desk, bar, overlay);
        }
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return None;
            }
            _ => return None,
        };
        let target = frame.texture.create_view(&Default::default());
        self.draw(&target, desk, bar, overlay);
        self.queue.present(frame);
        None
    }

    /// macOS: the layer's next drawable as a wgpu render target, drawn into, then presented
    /// with a handler that notes when it was on the screen (`presentedTime`). The command
    /// buffer that presents goes on wgpu's own queue after wgpu's, so it runs after the draw,
    /// as wgpu's own present would.
    #[cfg(target_os = "macos")]
    fn render_metal(
        &mut self,
        desk: Draw,
        bar: Option<Draw>,
        overlay: Option<Draw>,
    ) -> Option<Glass> {
        use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLTexture, MTLTextureType};
        use wgpu::hal::api::Metal;
        objc2::rc::autoreleasepool(|_| {
            let drawable = self.layer.as_ref()?.nextDrawable()?;
            let raw = objc2_quartz_core::CAMetalDrawable::texture(&*drawable);
            let (w, h) = (raw.width() as u32, raw.height() as u32);
            let hal = unsafe {
                wgpu::hal::metal::Device::texture_from_raw(
                    raw,
                    self.config.format,
                    MTLTextureType::Type2D,
                    1,
                    1,
                    wgpu::hal::CopyExtent {
                        width: w,
                        height: h,
                        depth: 1,
                    },
                    None,
                )
            };
            let desc = wgpu::TextureDescriptor {
                label: Some("drawable"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            };
            let texture = unsafe {
                self.device.create_texture_from_hal::<Metal>(
                    hal,
                    &desc,
                    wgpu::TextureUses::UNINITIALIZED,
                )
            };
            self.draw(
                &texture.create_view(&Default::default()),
                desk,
                bar,
                overlay,
            );
            let glass = Glass::default();
            let queue = unsafe { self.queue.as_hal::<Metal>() }?;
            let cb = queue.as_raw().commandBuffer()?;
            crate::macos::on_screen(&drawable, glass.clone());
            cb.presentDrawable(objc2::runtime::ProtocolObject::from_ref(&*drawable));
            cb.commit();
            Some(glass)
        })
    }

    fn draw(
        &self,
        target: &wgpu::TextureView,
        desk: Draw,
        bar: Option<Draw>,
        overlay: Option<Draw>,
    ) {
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            for (draw, quad, buf) in [
                (Some(desk), &self.desk, &self.desk_uniforms),
                (self.predict_draw, &self.predict, &self.predict_uniforms),
                (bar, &self.bar, &self.bar_uniforms),
                (overlay, &self.overlay, &self.overlay_uniforms),
            ] {
                let (Some(d), Some(q)) = (draw, quad) else {
                    continue;
                };
                let u = Uniforms {
                    rect: d.rect,
                    step: d.step,
                    taps: d.taps,
                    bright: d.bright,
                };
                self.queue.write_buffer(buf, 0, bytemuck::bytes_of(&u));
                pass.set_bind_group(0, if d.nearest { &q.nearest } else { &q.linear }, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([enc.finish()]);
    }
}

impl TileLayer {
    fn new(device: &wgpu::Device) -> TileLayer {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tiles"),
            source: wgpu::ShaderSource::Wgsl(TILES_SHADER.into()),
        });
        let tex = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tiles"),
            entries: &[tex(0), tex(1)],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tiles"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vmain"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fmain"),
                compilation_options: Default::default(),
                targets: &[Some(FORMAT.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        TileLayer {
            pipeline,
            layout,
            textures: None,
            any: false,
            stashes: Vec::new(),
        }
    }
}

impl Yuv {
    fn new(device: &wgpu::Device) -> Yuv {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv"),
            source: wgpu::ShaderSource::Wgsl(YUV_SHADER.into()),
        });
        let tex = |binding| wgpu::BindGroupLayoutEntry {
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
            label: Some("yuv"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex(1),
                tex(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vmain"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fmain"),
                compilation_options: Default::default(),
                targets: &[Some(FORMAT.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Yuv {
            pipeline,
            layout,
            uniforms,
            planes: None,
        }
    }

    fn planes(&self, device: &wgpu::Device, size: (u32, u32), sampler: &wgpu::Sampler) -> Planes {
        let tex = |w: u32, h: u32, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: w.max(1),
                    height: h.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = tex(size.0, size.1, wgpu::TextureFormat::R8Unorm);
        let uv = tex(
            size.0.div_ceil(2),
            size.1.div_ceil(2),
            wgpu::TextureFormat::Rg8Unorm,
        );
        let group = self.group(device, &y, &uv, sampler);
        Planes { size, y, uv, group }
    }

    /// The conversion's inputs: a luma and a chroma texture.
    fn group(
        &self,
        device: &wgpu::Device,
        y: &wgpu::Texture,
        uv: &wgpu::Texture,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let (yv, uvv) = (
            y.create_view(&Default::default()),
            uv.create_view(&Default::default()),
        );
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&yv),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uvv),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(m: [[f32; 4]; 3], y: f32, u: f32, v: f32) -> [f32; 3] {
        let x = [y, u, v, 1.0];
        m.map(|r| r.iter().zip(x).map(|(a, b)| a * b).sum())
    }

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.01)
    }

    #[test]
    fn yuv_to_rgb() {
        let full = yuv_matrix(true, false);
        let c = 128.0 / 255.0;
        assert!(close(rgb(full, 0.0, c, c), [0.0; 3]));
        assert!(close(rgb(full, 1.0, c, c), [1.0; 3]));
        // BT.709 red: Y 0.2126, Cb -0.1146, Cr 0.5.
        assert!(close(
            rgb(full, 0.2126, c - 0.1146, c + 0.5),
            [1.0, 0.0, 0.0]
        ));
        let limited = yuv_matrix(false, false);
        assert!(close(rgb(limited, 16.0 / 255.0, c, c), [0.0; 3]));
        assert!(close(rgb(limited, 235.0 / 255.0, c, c), [1.0; 3]));
        let bt601 = yuv_matrix(true, true);
        assert!(close(
            rgb(bt601, 0.299, c - 0.168736, c + 0.5),
            [1.0, 0.0, 0.0]
        ));
    }
}
