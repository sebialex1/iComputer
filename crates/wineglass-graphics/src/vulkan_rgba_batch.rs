use crate::scene::{Texture, Vertex};
use std::sync::mpsc;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const MAX_TEXELS: usize = 4 * 1024 * 1024;
const MAX_VERTICES: usize = 32_768;
const MAX_DRAWS: usize = 128;
const MAX_SOURCES: usize = 16;
const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;

pub fn batch_source_byte_limit() -> usize {
    static WIDE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *WIDE.get_or_init(|| {
        std::env::var_os("WINEGLASS_EXPERIMENTAL_WIDE_VULKAN_BATCH").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    }) {
        48 * 1024 * 1024
    } else {
        MAX_SOURCE_BYTES
    }
}
const ATTR: [wgpu::VertexAttribute; 3] =
    wgpu::vertex_attr_array![0=>Float32x2,1=>Float32x2,2=>Float32x4];
const SHADER: &str = r#"
struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32>, @location(1) color: vec4<f32> };
@vertex fn vs(@location(0) p: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) c: vec4<f32>) -> V {
    return V(vec4<f32>(2.0*p-vec2<f32>(1.0),0.0,1.0),uv,c);
}
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var sam: sampler;
@fragment fn fs(v: V)->@location(0) vec4<f32> { return textureSample(tex,sam,v.uv)*v.color; }
"#;

const EFFECT_SHADER: &str = r#"
struct Params { edges:vec4<f32>, wave:vec4<f32>, strength:vec4<f32>, aspect:vec4<f32>, mode:vec4<f32>, invert_color:vec4<f32> };
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var sam: sampler;
@group(0) @binding(2) var<uniform> p: Params;
@vertex fn vs(@builtin(vertex_index) i:u32) -> @builtin(position) vec4<f32> {
    // WGSL older backends only allow constant indexing on expression arrays.
    var pos=vec2<f32>(-1.0,-1.0);
    if i==1u { pos=vec2<f32>(3.0,-1.0); }
    if i==2u { pos=vec2<f32>(-1.0,3.0); }
    return vec4<f32>(pos,0.0,1.0);
}
fn wave_ramp(lo:f32, hi:f32, x:f32)->f32 {
    // GLES compatibility already defines this as a clamped polynomial; reversed
    // endpoints should not be delegated to WGSL smoothstep's undefined case.
    let t=clamp((x-lo)/(hi-lo),0.0,1.0);
    return t*t*(3.0-2.0*t);
}
@fragment fn fs(@builtin(position) pixel:vec4<f32>) -> @location(0) vec4<f32> {
    var uv=pixel.xy/vec2<f32>(textureDimensions(tex,0));
    if p.wave.x != 0.0 {
        var d=uv.x*p.aspect.z-p.wave.z;
        if p.mode.x!=0.0 { d=(uv.y*p.aspect.w-p.wave.z)*p.aspect.x; }
        let attenuation=clamp(1.0-abs(d)*p.wave.w,0.0,1.0);
        if p.mode.y!=0.0 { d=abs(d); }
        if p.mode.z!=0.0 { d=1.0-d; }
        let band=clamp(wave_ramp(p.edges.x,p.edges.y,d)-wave_ramp(p.edges.z,p.edges.w,d),0.0,1.0);
        let wave=attenuation*band*sin(d*p.wave.y-p.wave.x);
        uv+=wave*p.strength.xy*vec2<f32>(1.0,p.aspect.y);
    }
    let center=textureSampleLevel(tex,sam,uv,0.0);
    var result=center;
    if any(p.strength.zw!=vec2<f32>(0.0)) {
        let red=textureSampleLevel(tex,sam,uv+p.strength.zw,0.0);
        let blue=textureSampleLevel(tex,sam,uv-p.strength.zw,0.0);
        result=vec4<f32>(red.r,center.g,blue.b,max(red.a,max(center.a,blue.a)));
    }
    let tint=p.invert_color.xyz;
    let rgb=result.rgb*(vec3<f32>(1.0)-tint)+(vec3<f32>(1.0)-result.rgb)*tint;
    return vec4<f32>(rgb,result.a);
}
"#;

/// A shader evaluator for this narrowly verified UV expression, not a way to
/// accept arbitrary GLSL. Callers must prove guards/descriptor and sampler
/// semantics independently before sending one of these to the GPU.
pub struct ResidentSampleEffect {
    pub edges: [f32; 4],
    pub time: f32,
    pub waves: f32,
    pub center: f32,
    pub max_distance: f32,
    pub strength: [f32; 2],
    pub chromatic: [f32; 2],
    pub invert_color: [f32; 3],
    pub aspect: f32,
    pub aspect_inv: f32,
    pub scale_inv: [f32; 2],
    pub axis_y: bool,
    pub dual: bool,
    pub reverse: bool,
}

impl ResidentSampleEffect {
    fn uniform_bytes(&self) -> Option<Vec<u8>> {
        let lanes = [
            self.edges,
            [self.time, self.waves, self.center, self.max_distance],
            [
                self.strength[0],
                self.strength[1],
                self.chromatic[0],
                self.chromatic[1],
            ],
            [
                self.aspect,
                self.aspect_inv,
                self.scale_inv[0],
                self.scale_inv[1],
            ],
            [
                u32::from(self.axis_y) as f32,
                u32::from(self.dual) as f32,
                u32::from(self.reverse) as f32,
                0.,
            ],
            [
                self.invert_color[0],
                self.invert_color[1],
                self.invert_color[2],
                0.,
            ],
        ];
        if lanes
            .iter()
            .flatten()
            .any(|f| !f.is_finite() || f.abs() > 4096.)
            || self.chromatic.iter().any(|f| f.abs() > 1.)
            || self.invert_color.iter().any(|f| !(0. ..=1.).contains(f))
            || (self.time != 0.
                && (self.edges[0] == self.edges[1] || self.edges[2] == self.edges[3]))
        {
            return None;
        }
        Some(
            lanes
                .into_iter()
                .flatten()
                .flat_map(f32::to_le_bytes)
                .collect(),
        )
    }
}
/// Narrow offscreen RGBA8 prototype. The caller must flush an ordered queue
/// on target changes, clear, readback, mixed unsupported state, or CPU fallback.
/// If try_draw_batch returns None, replay ALL original draws in CPU order.
/// Only ordinary clipped affine, no-depth/cull, clamp/linear triangles
/// should enter this API. Keep application state and CPU backing immutable
/// until the returned texture is available.
pub struct VulkanRgbaBatch {
    device: std::sync::Arc<wgpu::Device>,
    queue: std::sync::Arc<wgpu::Queue>,
    pipelines: [wgpu::RenderPipeline; 5],
    effect_pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    vertex: wgpu::Buffer,
    effect_readback_scratch: Option<EffectReadbackScratch>,
    reuse_effect_readback: bool,
    samplers: [wgpu::Sampler; 18],
    unusable: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
struct EffectReadbackScratch {
    size: [u32; 2],
    target: wgpu::Texture,
    effect: (wgpu::Texture, wgpu::Buffer),
    transfer: wgpu::Buffer,
}

/// CPU renderer's top-origin positions and guest lower-left scissor box.
pub struct RgbaBatchDraw<'a> {
    pub source: usize,
    pub vertices: &'a [Vertex],
    pub scissor: Option<[i32; 4]>,
    pub blend: usize,
    pub wrap: [u32; 2],
    pub linear: bool,
}
fn extent(size: [u32; 2]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: size[0],
        height: size[1],
        depth_or_array_layers: 1,
    }
}
fn create_texture(
    device: &wgpu::Device,
    size: [u32; 2],
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: extent(size),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage,
        view_formats: &[],
    })
}
fn valid_size(texture: &Texture) -> Option<[u32; 2]> {
    let [w, h] = texture.size;
    let pixels = w.checked_mul(h)?;
    if w == 0
        || h == 0
        || w > 4096
        || h > 4096
        || pixels > MAX_TEXELS
        || texture.rgba.len() != pixels * 4
    {
        return None;
    }
    Some([w as u32, h as u32])
}
fn clip(size: [u32; 2], scissor: Option<[i32; 4]>) -> Option<[u32; 4]> {
    let [w, h] = size.map(|n| n as i32);
    let Some([x, y, sx, sy]) = scissor else {
        return Some([0, 0, size[0], size[1]]);
    };
    let [l, t] = [x.clamp(0, w), y.clamp(0, h)];
    let [r, b] = [
        x.saturating_add(sx.max(0)).clamp(0, w),
        y.saturating_add(sy.max(0)).clamp(0, h),
    ];
    (r > l && b > t).then_some([l as u32, t as u32, (r - l) as u32, (b - t) as u32])
}
enum Output {
    Cpu(Texture),
    Resident(crate::resident_present::ResidentGuestImage),
}
impl VulkanRgbaBatch {
    pub fn new() -> Option<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))?;
        if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
            return None;
        }
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                label: Some("wineglass RGBA batch"),
            },
            None,
        ))
        .ok()?;
        Self::on_device(
            std::sync::Arc::new(device),
            std::sync::Arc::new(queue),
            true,
        )
    }

    /// Initialize borrowed window-device pipelines on the shell thread,
    /// before publishing access. Do not replace its global error handler.
    pub(crate) fn on_device(
        device: std::sync::Arc<wgpu::Device>,
        queue: std::sync::Arc<wgpu::Queue>,
        own_handler: bool,
    ) -> Option<Self> {
        let unusable = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&unusable);
        if own_handler {
            device.on_uncaptured_error(Box::new(move |_| {
                flag.store(true, std::sync::atomic::Ordering::Relaxed)
            }));
        }
        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        use wgpu::BlendFactor::{Dst, One, OneMinusSrcAlpha, SrcAlpha};
        let supported = [
            None,
            Some((SrcAlpha, OneMinusSrcAlpha)),
            Some((One, OneMinusSrcAlpha)),
            Some((SrcAlpha, One)),
            Some((Dst, OneMinusSrcAlpha)),
        ];
        let pipelines = supported.map(|blend| {
            let blend = blend.map(|(src_factor, dst_factor)| {
                let component = wgpu::BlendComponent {
                    src_factor,
                    dst_factor,
                    operation: wgpu::BlendOperation::Add,
                };
                wgpu::BlendState {
                    color: component,
                    alpha: component,
                }
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: Some(&pipeline_layout),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: "vs",
                    compilation_options: Default::default(),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: 32,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &ATTR,
                    }],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: "fs",
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: FORMAT,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
            })
        });
        let effect_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("guarded UV combined effect"),
            source: wgpu::ShaderSource::Wgsl(EFFECT_SHADER.into()),
        });
        let effect_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            vertex: wgpu::VertexState {
                module: &effect_shader,
                entry_point: "vs",
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &effect_shader,
                entry_point: "fs",
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
        });
        let vertex = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (MAX_VERTICES * 32) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let modes = [
            wgpu::AddressMode::ClampToEdge,
            wgpu::AddressMode::Repeat,
            wgpu::AddressMode::MirrorRepeat,
        ];
        let samplers = std::array::from_fn(|i| {
            let filter = if i < 9 {
                wgpu::FilterMode::Nearest
            } else {
                wgpu::FilterMode::Linear
            };
            device.create_sampler(&wgpu::SamplerDescriptor {
                address_mode_u: modes[i % 3],
                address_mode_v: modes[(i / 3) % 3],
                min_filter: filter,
                mag_filter: filter,
                ..Default::default()
            })
        });
        if pollster::block_on(device.pop_error_scope()).is_some() {
            return None;
        }
        Some(Self {
            device,
            queue,
            pipelines,
            effect_pipeline,
            layout,
            vertex,
            samplers,
            unusable,
            effect_readback_scratch: None,
            reuse_effect_readback: std::env::var_os("WINEGLASS_EXPERIMENTAL_REUSE_EFFECT_READBACK")
                .is_some_and(|v| v == "1"),
        })
    }
    pub fn try_draw_batch(
        &mut self,
        initial: &Texture,
        sources: &[&Texture],
        draws: &[RgbaBatchDraw<'_>],
    ) -> Option<Texture> {
        self.try_draw_batch_and_sample(initial, sources, draws, None)
    }

    /// Render to the first texture and optionally run the guarded sampler on
    /// that GPU view before the single CPU observation. No intermediate map,
    /// readback, upload, or synchronization between the two render passes.
    pub fn try_draw_batch_and_sample(
        &mut self,
        initial: &Texture,
        sources: &[&Texture],
        draws: &[RgbaBatchDraw<'_>],
        effect: Option<&ResidentSampleEffect>,
    ) -> Option<Texture> {
        match self.try_encode(initial, sources, draws, effect, None)? {
            Output::Cpu(texture) => Some(texture),
            Output::Resident(_) => None,
        }
    }

    pub(crate) fn try_resident_image(
        &mut self,
        initial: &Texture,
        sources: &[&Texture],
        draws: &[RgbaBatchDraw<'_>],
        effect: Option<&ResidentSampleEffect>,
        presenter: &crate::resident_present::SharedPresentGpu,
    ) -> Option<crate::resident_present::ResidentGuestImage> {
        match self.try_encode(initial, sources, draws, effect, Some(presenter))? {
            Output::Resident(texture) => Some(texture),
            Output::Cpu(_) => None,
        }
    }
    fn try_encode(
        &mut self,
        initial: &Texture,
        sources: &[&Texture],
        draws: &[RgbaBatchDraw<'_>],
        effect: Option<&ResidentSampleEffect>,
        presenter: Option<&crate::resident_present::SharedPresentGpu>,
    ) -> Option<Output> {
        let uniform = match effect {
            Some(effect) => Some(effect.uniform_bytes()?),
            None => None,
        };
        if self.unusable.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let size = valid_size(initial)?;
        if (uniform.is_none() && draws.is_empty())
            || draws.len() > MAX_DRAWS
            || (sources.is_empty() && !draws.is_empty())
            || sources.len() > MAX_SOURCES
        {
            return None;
        }
        let mut bytes = 0usize;
        let src_sizes = sources
            .iter()
            .map(|&source| {
                if std::ptr::eq(initial, source) {
                    return None;
                }
                bytes = bytes.checked_add(source.rgba.len())?;
                if bytes > batch_source_byte_limit() {
                    return None;
                }
                valid_size(source)
            })
            .collect::<Option<Vec<_>>>()?;
        let mut packed = Vec::new();
        let mut commands = Vec::with_capacity(draws.len());
        let mut group_keys = Vec::new();
        let wrap_index = |mode| match mode {
            0x812f => Some(0),
            0x2901 => Some(1),
            0x8370 => Some(2),
            _ => None,
        };
        for draw in draws {
            let sampler_index = wrap_index(draw.wrap[0])?
                + 3 * wrap_index(draw.wrap[1])?
                + 9 * usize::from(draw.linear);
            if draw.blend >= self.pipelines.len() {
                return None;
            }
            let key = (draw.source, sampler_index);
            let group = group_keys
                .iter()
                .position(|k| *k == key)
                .unwrap_or_else(|| {
                    let i = group_keys.len();
                    group_keys.push(key);
                    i
                });
            if draw.source >= sources.len() {
                return None;
            }
            let n = draw.vertices.len();
            if n == 0 {
                continue;
            }
            let start = packed.len() / 32;
            let end = start.checked_add(n)?;
            // Keep transform inside the viewport to avoid differing clipping rules.
            if end > MAX_VERTICES
                || n % 3 != 0
                || draw.vertices.iter().any(|v| {
                    v.pos.iter().any(|p| !p.is_finite() || p.abs() > 16.)
                        || v.uv.iter().any(|x| !x.is_finite())
                })
            {
                return None;
            }
            if let Some(scissor) = clip(size, draw.scissor) {
                packed.extend(draw.vertices.iter().flat_map(|v| {
                    v.pos
                        .into_iter()
                        .chain(v.uv)
                        .chain(v.color.map(|x| f32::from(x) / 255.))
                        .flat_map(f32::to_le_bytes)
                }));
                commands.push((start as u32..end as u32, scissor, draw.blend, group));
            }
        }
        if commands.is_empty() && uniform.is_none() {
            return Some(Output::Cpu(initial.clone()));
        }
        let uploads: Vec<_> = src_sizes
            .iter()
            .map(|&size| {
                create_texture(
                    &self.device,
                    size,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                )
            })
            .collect();
        // Only a synchronous effect bake can reuse these resources. A published
        // image may be sampled later by a desktop presenter and is never pooled.
        let reuse = self.reuse_effect_readback
            && uniform.is_some()
            && presenter.is_none()
            && size[0] * size[1] <= 1024 * 1024;
        let (target, effect_resources, transfer) = match reuse
            .then(|| self.effect_readback_scratch.take())
            .flatten()
            .filter(|s| s.size == size)
        {
            Some(EffectReadbackScratch {
                target,
                effect,
                transfer,
                ..
            }) => {
                static REUSED: std::sync::Once = std::sync::Once::new();
                REUSED.call_once(|| {
                    eprintln!(
                        "[gles:resident-effect-reuse] reused synchronous effect scratch {}x{}",
                        size[0], size[1]
                    )
                });
                (Some(target), Some(effect), Some(transfer))
            }
            None => (None, None, None),
        };
        let dst = target.unwrap_or_else(|| {
            create_texture(
                &self.device,
                size,
                wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            )
        });
        for (gpu, cpu, size) in uploads
            .iter()
            .zip(sources.iter().copied())
            .zip(src_sizes)
            .map(|((gpu, cpu), s)| (gpu, cpu, s))
            .chain(std::iter::once((&dst, initial, size)))
        {
            self.queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: gpu,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &cpu.rgba,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(size[0] * 4),
                    rows_per_image: Some(size[1]),
                },
                extent(size),
            );
        }
        if !packed.is_empty() {
            self.queue.write_buffer(&self.vertex, 0, &packed);
        }
        let dst_view = dst.create_view(&Default::default());
        let groups: Vec<_> = group_keys
            .iter()
            .map(|&(source, sampler)| {
                let src = &uploads[source];
                let src_view = src.create_view(&Default::default());
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&src_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.samplers[sampler]),
                        },
                    ],
                })
            })
            .collect();
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &dst_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
            });
            pass.set_vertex_buffer(0, self.vertex.slice(..));
            for (range, [x, y, w, h], blend, source) in commands {
                pass.set_pipeline(&self.pipelines[blend]);
                pass.set_bind_group(0, &groups[source], &[]);
                pass.set_scissor_rect(x, y, w, h);
                pass.draw(range, 0..1);
            }
        }
        let sampled = uniform.map(|bytes| {
            let (post, saved_uniform) = match effect_resources {
                Some((post, uniform)) => (post, Some(uniform)),
                None => (
                    create_texture(
                        &self.device,
                        size,
                        wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::COPY_SRC
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                    ),
                    None,
                ),
            };
            let post_view = post.create_view(&Default::default());
            let uniform = saved_uniform.unwrap_or_else(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: bytes.len() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            });
            self.queue.write_buffer(&uniform, 0, &bytes);
            let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.effect_pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&dst_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.samplers[9]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: uniform.as_entire_binding(),
                    },
                ],
            });
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &post_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                });
                pass.set_pipeline(&self.effect_pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            (post, uniform)
        });
        if let Some(window) = presenter {
            let frame = window.record_batch_texture(
                &self.device,
                &mut enc,
                sampled.as_ref().map(|(post, _)| post).unwrap_or(&dst),
                size,
            )?;
            window.submit_before_publish(enc);
            return Some(Output::Resident(frame));
        }
        let stride = (size[0] * 4).div_ceil(256) * 256;
        let transfer = transfer.unwrap_or_else(|| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(stride * size[1]),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        enc.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: sampled.as_ref().map(|(post, _)| post).unwrap_or(&dst),
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &transfer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(size[1]),
                },
            },
            extent(size),
        );
        let _submission = self.queue.submit([enc.finish()]);
        let slice = transfer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            self.device.poll(wgpu::Maintain::Poll);
            match rx.try_recv() {
                Ok(Ok(())) => break,
                Err(mpsc::TryRecvError::Empty)
                    if std::time::Instant::now() < deadline
                        && !self.unusable.load(std::sync::atomic::Ordering::Relaxed) =>
                {
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
                _ => {
                    self.effect_readback_scratch = None;
                    self.unusable
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    return None;
                }
            }
        }
        let mapped = slice.get_mapped_range();
        let mut rgba = Vec::with_capacity(initial.rgba.len());
        for row in mapped.chunks_exact(stride as usize) {
            rgba.extend_from_slice(&row[..(size[0] * 4) as usize])
        }
        drop(mapped);
        transfer.unmap();
        if reuse {
            self.effect_readback_scratch = sampled.map(|effect| EffectReadbackScratch {
                size,
                target: dst,
                effect,
                transfer,
            });
        }
        Some(Output::Cpu(Texture {
            size: initial.size,
            rgba,
        }))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires native Vulkan"]
    fn native_retained_effect_scratch_matches_fresh() {
        let mut batch = VulkanRgbaBatch::new().expect("native Vulkan");
        let (w, h) = (844, 390);
        let source = Texture {
            size: [257, 129],
            rgba: (0..257usize * 129)
                .flat_map(|i| {
                    [
                        (i % 251) as u8,
                        (i / 11 % 239) as u8,
                        (i / 7 % 241) as u8,
                        (i / 3 % 253) as u8,
                    ]
                })
                .collect(),
        };
        let mut initial = Texture {
            size: [w, h],
            rgba: [30, 40, 50, 123].repeat(w * h),
        };
        let vertices = quad([223, 255, 177, 128]);
        let draws: Vec<_> = (0..28)
            .map(|i| RgbaBatchDraw {
                source: 0,
                vertices: &vertices,
                scissor: Some([(i * 29) + 3, 9, 24, 375]),
                blend: 1,
                wrap: [0x812f; 2],
                linear: true,
            })
            .collect();
        let mut effect = ResidentSampleEffect {
            edges: [-0.8, -0.45, 0.65, 0.95],
            time: 4.3193336,
            waves: 14.,
            center: 0.35,
            max_distance: 0.85,
            strength: [0.15, -0.08],
            chromatic: [0.06, 0.029],
            invert_color: [0.75, 0.25, 0.],
            aspect: 1.75,
            aspect_inv: 1. / 1.75,
            scale_inv: [1.; 2],
            axis_y: true,
            dual: false,
            reverse: false,
        };
        let mut timings = [Vec::new(), Vec::new()];
        for i in 0..10 {
            initial.rgba[0..4].copy_from_slice(&[i * 12, i * 17, i * 23, i * 19]);
            effect.time += 0.06;
            let order = if i % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            let pair = order.map(|reuse| {
                batch.reuse_effect_readback = reuse;
                let t = std::time::Instant::now();
                let result = batch
                    .try_draw_batch_and_sample(&initial, &[&source], &draws, Some(&effect))
                    .unwrap();
                if i >= 2 {
                    timings[usize::from(reuse)].push(t.elapsed());
                }
                result
            });
            assert_eq!(
                pair[0].rgba, pair[1].rgba,
                "changed semantic output after reusing on draw {i}"
            );
        }
        let [fresh, reused] = timings.map(|mut x| {
            x.sort();
            x[x.len() / 2]
        });
        eprintln!("synthetic retained effect at {w}x{h}: fresh={fresh:?}; reused={reused:?}; rgba identical");
    }

    use super::*;
    fn quad(color: [u8; 4]) -> [Vertex; 6] {
        [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| Vertex {
            pos,
            uv: pos,
            color,
        })
    }

    #[test]
    #[ignore = "requires a native non-CPU Vulkan adapter"]
    fn native_resident_wave_and_chroma_matches_cpu_composition() {
        let mut batch = VulkanRgbaBatch::new().expect("native Vulkan");
        let (w, h) = (33usize, 19usize);
        let source = Texture {
            size: [w, h],
            rgba: (0..w * h)
                .flat_map(|i| {
                    let (x, y) = (i % w, i / w);
                    [
                        (x * 7) as u8,
                        (y * 11) as u8,
                        ((x + y) * 3) as u8,
                        (19 + x * 3 + y * 5) as u8,
                    ]
                })
                .collect(),
        };
        let initial = Texture {
            size: [w, h],
            rgba: [30, 40, 50, 123].repeat(w * h),
        };
        let plain = quad([255; 4]);
        let draws = [RgbaBatchDraw {
            source: 0,
            vertices: &plain,
            scissor: None,
            blend: 0,
            wrap: [0x812f; 2],
            linear: true,
        }];
        let reference = batch
            .try_draw_batch(&initial, &[&source], &draws)
            .expect("reference batch");
        for (axis_y, dual, reverse, edges) in [
            (false, false, false, [-0.8, -0.45, 0.65, 0.95]),
            (true, true, true, [-0.45, -0.8, 0.95, 0.65]),
        ] {
            let effect = ResidentSampleEffect {
                edges,
                time: 4.3193336,
                waves: 14.,
                center: 0.35,
                max_distance: 0.85,
                strength: [0.15, -0.08],
                chromatic: [0.06, 0.029],
                invert_color: if axis_y {
                    [1. / 6., 1. / 12., 1. / 12.]
                } else {
                    [0.; 3]
                },
                aspect: 1.75,
                aspect_inv: 1. / 1.75,
                scale_inv: [1., 1.],
                axis_y,
                dual,
                reverse,
            };
            let output = batch
                .try_draw_batch_and_sample(&initial, &[&source], &draws, Some(&effect))
                .expect("resident combined pass");
            let just_effect = batch
                .try_draw_batch_and_sample(&reference, &[], &[], Some(&effect))
                .expect("shader after an earlier raw texture observation");
            assert_eq!(just_effect, output);
            assert_ne!(output, reference);
            let tap = |[u, v]: [f32; 2]| -> [f32; 4] {
                let px = (u * w as f32 - 0.5).clamp(0., (w - 1) as f32);
                let py = (v * h as f32 - 0.5).clamp(0., (h - 1) as f32);
                let (i, j) = (px as usize, py as usize);
                let (a, b) = (px - i as f32, py - j as f32);
                let tex = |x, y, c| {
                    f32::from(
                        reference.rgba
                            [((y as usize).min(h - 1) * w + (x as usize).min(w - 1)) * 4 + c],
                    )
                };
                std::array::from_fn(|c| {
                    (tex(i, j, c) * (1. - a) + tex(i + 1, j, c) * a) * (1. - b)
                        + (tex(i, j + 1, c) * (1. - a) + tex(i + 1, j + 1, c) * a) * b
                })
            };
            for y in 0..h {
                for x in 0..w {
                    let [u, v] = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
                    let raw_d = if axis_y {
                        (v - effect.center) * effect.aspect
                    } else {
                        u - effect.center
                    };
                    let atten = (1. - raw_d.abs() * effect.max_distance).clamp(0., 1.);
                    let mut d = if dual { raw_d.abs() } else { raw_d };
                    if reverse {
                        d = 1. - d;
                    }
                    let smooth = |a: f32, b: f32| {
                        let t = ((d - a) / (b - a)).clamp(0., 1.);
                        t * t * (3. - 2. * t)
                    };
                    let band = (smooth(effect.edges[0], effect.edges[1])
                        - smooth(effect.edges[2], effect.edges[3]))
                    .clamp(0., 1.);
                    let a = atten * band * (d * effect.waves - effect.time).sin();
                    let [u, v] = [
                        u + a * effect.strength[0],
                        v + a * effect.strength[1] * effect.aspect_inv,
                    ];
                    let [dx, dy] = effect.chromatic;
                    let center = tap([u, v]);
                    let red = tap([u + dx, v + dy]);
                    let blue = tap([u - dx, v - dy]);
                    let mut expect = [
                        red[0],
                        center[1],
                        blue[2],
                        red[3].max(center[3]).max(blue[3]),
                    ];
                    for (channel, strength) in expect[..3].iter_mut().zip(effect.invert_color) {
                        let value = *channel;
                        *channel = value * (1. - strength) + (255. - value) * strength;
                    }
                    let expect = expect.map(|f| f.round() as u8);
                    let actual = &output.rgba[(y * w + x) * 4..][..4];
                    assert!(
                        expect.iter().zip(actual).all(|(&a, &b)| a.abs_diff(b) <= 2),
                        "axis_y={axis_y} ({x},{y}): got {actual:?}, expected {expect:?}"
                    );
                }
            }
        }
        let invalid = ResidentSampleEffect {
            edges: [0., 0., 0.4, 1.],
            time: 1.,
            waves: 1.,
            center: 0.,
            max_distance: 1.,
            strength: [1., 0.],
            chromatic: [0.; 2],
            invert_color: [0.; 3],
            aspect: 1.,
            aspect_inv: 1.,
            scale_inv: [1.; 2],
            axis_y: false,
            dual: false,
            reverse: false,
        };
        assert!(batch
            .try_draw_batch_and_sample(&initial, &[&source], &draws, Some(&invalid))
            .is_none());
    }

    #[test]
    #[ignore = "requires a native non-CPU Vulkan adapter"]
    fn native_batch_observes_ordered_replace_blend_and_scissor() {
        let mut batch = VulkanRgbaBatch::new().expect("native Vulkan");
        let initial = Texture {
            size: [8, 8],
            rgba: [7, 8, 9, 255].repeat(64),
        };
        let source = Texture {
            size: [2, 2],
            rgba: [255; 16].to_vec(),
        };
        let red = quad([255, 0, 0, 255]);
        let green = quad([255, 255, 255, 128]);
        let second = Texture {
            size: [2, 2],
            rgba: [0, 255, 0, 255].repeat(4),
        };
        let draws = [
            RgbaBatchDraw {
                vertices: &red,
                source: 0,
                scissor: Some([1, 2, 4, 4]),
                blend: 0,
                wrap: [0x812f; 2],
                linear: true,
            },
            RgbaBatchDraw {
                vertices: &green,
                source: 1,
                scissor: Some([2, 3, 1, 1]),
                blend: 1,
                wrap: [0x812f; 2],
                linear: true,
            },
        ];
        let result = batch
            .try_draw_batch(&initial, &[&source, &second], &draws)
            .expect("GPU batch");
        let pixel = |x: usize, y: usize| &result.rgba[(y * 8 + x) * 4..][..4];
        assert_eq!(pixel(0, 0), [7, 8, 9, 255]);
        assert_eq!(pixel(1, 2), [255, 0, 0, 255]);
        assert_eq!(pixel(2, 4), [255, 0, 0, 255]);
        let mixed = [127u8, 128, 0, 191];
        assert!(pixel(2, 3)
            .iter()
            .zip(mixed)
            .all(|(&a, b)| a.abs_diff(b) <= 1));
        assert_eq!(initial.rgba, [7, 8, 9, 255].repeat(64));
        let bad = quad([10, 20, 30, 40]);
        let invalid = RgbaBatchDraw {
            vertices: &bad[..4],
            source: 0,
            scissor: None,
            blend: 0,
            wrap: [0x812f; 2],
            linear: true,
        };
        assert!(batch
            .try_draw_batch(&initial, &[&source], &[invalid])
            .is_none());
        assert!(batch
            .try_draw_batch(&initial, &[&initial, &second], &draws)
            .is_none());
    }
}

#[cfg(test)]
mod wide_batch_test {
    use super::*;
    #[test]
    #[ignore = "native Vulkan environment"]
    fn native_wide_batch_matches_split_source_byte_budget() {
        assert_eq!(
            batch_source_byte_limit(),
            48 * 1024 * 1024,
            "run with WINEGLASS_EXPERIMENTAL_WIDE_VULKAN_BATCH=1"
        );
        let mut gpu = VulkanRgbaBatch::new().expect("native Vulkan");
        let input = Texture {
            size: [32, 16],
            rgba: [97, 63, 38, 151].repeat(32 * 16),
        };
        // Three 12 MiB inputs exceed stock 32 MiB while remaining below the
        // experimental limit and never exceeding an individual texture cap.
        let images =
            [[201, 51, 124, 186], [33, 171, 71, 146], [92, 47, 215, 217]].map(|rgba| Texture {
                size: [2048, 1536],
                rgba: rgba.repeat(2048 * 1536),
            });
        let sources = [&images[0], &images[1], &images[2]];
        let vertices =
            [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| Vertex {
                pos,
                uv: pos,
                color: [255; 4],
            });
        let draw = |source, clip| RgbaBatchDraw {
            source,
            vertices: &vertices,
            scissor: Some(clip),
            blend: 1,
            wrap: [0x812f; 2],
            linear: false,
        };
        let left = [0, 0, 20, 16];
        let top = [0, 0, 32, 12];
        let right = [12, 0, 20, 16];
        let split = gpu
            .try_draw_batch(&input, &sources[..2], &[draw(0, left), draw(1, top)])
            .unwrap();
        let split = gpu
            .try_draw_batch(&split, &sources[2..], &[draw(0, right)])
            .unwrap();
        let combined = gpu
            .try_draw_batch(
                &input,
                &sources,
                &[draw(0, left), draw(1, top), draw(2, right)],
            )
            .unwrap();
        assert_eq!(split, combined);
    }
}
