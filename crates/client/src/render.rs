//! Drawing: the desktop as one texture on a quad, the bar as another. The VNC reader's changed
//! rectangles are the only uploads; zooming and panning just move the quad.
//!
//! Zoomed out (5120 px into a laptop window) each screen pixel averages the desktop pixels
//! under it, a grid of up to 6x6 samples, instead of picking one and shimmering as the picture
//! moves. Enlarged, pixels stay crisp (nearest); in between, linear.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use winit::event_loop::ActiveEventLoop;
use winit::window::Window;

use crate::zrle::Area;

const SHADER: &str = r"
struct U { rect: vec4<f32>, step: vec2<f32>, taps: i32, pad: i32 };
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
        return vec4<f32>(textureSampleLevel(t, s, i.uv, 0.0).rgb, 1.0);
    }
    var acc = vec3<f32>(0.0);
    for (var a = 0; a < n; a++) {
        for (var b = 0; b < n; b++) {
            let off = (vec2<f32>(f32(a), f32(b)) + 0.5) / f32(n) - 0.5;
            acc += textureSampleLevel(t, s, i.uv + off * u.step, 0.0).rgb;
        }
    }
    return vec4<f32>(acc / f32(n * n), 1.0);
}
";

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    rect: [f32; 4],
    step: [f32; 2],
    taps: i32,
    pad: i32,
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
}

/// The texture format of both the desktop's pixels (as VNC sends them) and the bar's.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

impl Renderer {
    pub fn new(event_loop: &ActiveEventLoop, window: Arc<Window>) -> Self {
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
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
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
        Renderer {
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
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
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

    /// New pixels for part of the desktop.
    pub fn upload(&self, a: Area, data: &[u8]) {
        if let Some(q) = &self.desk {
            self.write(&q.texture, a, data);
        }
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

    pub fn render(&mut self, desk: Draw, bar: Option<Draw>) {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            _ => return,
        };
        let target = frame.texture.create_view(&Default::default());
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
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
                (bar, &self.bar, &self.bar_uniforms),
            ] {
                let (Some(d), Some(q)) = (draw, quad) else {
                    continue;
                };
                let u = Uniforms {
                    rect: d.rect,
                    step: d.step,
                    taps: d.taps,
                    pad: 0,
                };
                self.queue.write_buffer(buf, 0, bytemuck::bytes_of(&u));
                pass.set_bind_group(0, if d.nearest { &q.nearest } else { &q.linear }, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([enc.finish()]);
        self.queue.present(frame);
    }
}
