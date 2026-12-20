//! Synthetic-tested GPU-only straight guest RGBA to egui's native image format.
//! A GPU frame is immutable after publication. The producer/presenter must
//! both hold the same std::sync::Arc-wrapped device and queue.
use std::sync::Arc;
const RAW: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const PRESENT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const MAX_TEXELS: u64 = 4 * 1024 * 1024;
const SHADER: &str = r#"
@group(0) @binding(0) var source: texture_2d<f32>;
@vertex fn vs(@builtin(vertex_index) i:u32)->@builtin(position) vec4<f32>{
 var p=vec2<f32>(-1.0,-1.0);
 if i==1u {p=vec2<f32>(3.0,-1.0);}
 if i==2u {p=vec2<f32>(-1.0,3.0);}
 return vec4<f32>(p,0.0,1.0);
}
fn linear_from_srgb(x: vec3<f32>)->vec3<f32>{
 return select(pow((x+vec3<f32>(0.055))/vec3<f32>(1.055),vec3<f32>(2.4)),
    x/vec3<f32>(12.92),x<=vec3<f32>(0.04045));
}
@fragment fn fs(@builtin(position) p:vec4<f32>)->@location(0) vec4<f32>{
 let rgba=textureLoad(source,vec2<i32>(p.xy),0);
 // The destination is sRGB: fixed-function encoding preserves egui's
 // premultiplied sRGBA byte convention without CPU conversion.
 return vec4<f32>(linear_from_srgb(rgba.rgb)*rgba.a,rgba.a);
}"#;

pub struct SharedPresentGpu {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    pipeline: wgpu::RenderPipeline,
    shared_batch: Option<std::sync::Mutex<crate::vulkan_rgba_batch::VulkanRgbaBatch>>,
}
pub struct RawGuestImage {
    owner: Arc<wgpu::Device>,
    texture: wgpu::Texture,
    pub size: [u32; 2],
}
pub struct ResidentGuestImage {
    fallback: std::sync::OnceLock<Option<Arc<crate::scene::Texture>>>,
    recover: std::sync::Mutex<Option<Box<dyn FnOnce() -> Option<crate::scene::Texture> + Send>>>,

    owner: Arc<wgpu::Device>,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    pub size: [u32; 2],
}

impl std::fmt::Debug for ResidentGuestImage {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("ResidentGuestImage")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}
impl PartialEq for ResidentGuestImage {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl ResidentGuestImage {
    pub fn with_fallback(
        mut self,
        fallback: impl FnOnce() -> Option<crate::scene::Texture> + Send + 'static,
    ) -> Self {
        *self.recover.get_mut().unwrap() = Some(Box::new(fallback));
        self
    }
    pub fn has_fallback(&self) -> bool {
        self.fallback.get().is_some_and(Option::is_some)
            || self.recover.lock().is_ok_and(|f| f.is_some())
    }
    pub fn cpu_fallback(&self) -> Option<&Arc<crate::scene::Texture>> {
        self.fallback
            .get_or_init(|| {
                let recover = self.recover.lock().ok()?.take()?;
                recover().map(Arc::new)
            })
            .as_ref()
    }
}
impl RawGuestImage {
    /// Record the guest's ordinary/effect pass into this view on the same device.
    pub fn render_view(&self) -> wgpu::TextureView {
        self.texture.create_view(&Default::default())
    }
}
impl SharedPresentGpu {
    pub fn new(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("premultiply resident guest image for egui"),
            layout: None,
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: "vs",
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: "fs",
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: PRESENT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
        });
        let shared_batch = crate::vulkan_rgba_batch::VulkanRgbaBatch::on_device(
            device.clone(),
            queue.clone(),
            false,
        )
        .map(std::sync::Mutex::new);
        Self {
            device,
            queue,
            pipeline,
            shared_batch,
        }
    }

    pub fn raw_image(&self, size: [u32; 2]) -> Option<RawGuestImage> {
        let max = self.device.limits().max_texture_dimension_2d;
        if size.into_iter().any(|d| d == 0 || d > max)
            || u64::from(size[0]) * u64::from(size[1]) > MAX_TEXELS
        {
            return None;
        }
        let texture = create(
            &self.device,
            size,
            RAW,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        Some(RawGuestImage {
            owner: self.device.clone(),
            texture,
            size,
        })
    }

    /// The caller records ordinary/effect rendering before this pass in the
    /// same encoder, then submits via the shared queue before publishing it.
    /// No CPU map/readback is performed by either operation.
    pub fn record_present_image(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &RawGuestImage,
    ) -> Option<ResidentGuestImage> {
        if !Arc::ptr_eq(&self.device, &source.owner) {
            return None;
        }
        self.record_batch_texture(&source.owner, encoder, &source.texture, source.size)
    }

    pub fn try_batch_effect(
        &self,
        initial: &crate::scene::Texture,
        sources: &[&crate::scene::Texture],
        draws: &[crate::vulkan_rgba_batch::RgbaBatchDraw<'_>],
        effect: &crate::vulkan_rgba_batch::ResidentSampleEffect,
    ) -> Option<ResidentGuestImage> {
        self.shared_batch.as_ref()?.lock().ok()?.try_resident_image(
            initial,
            sources,
            draws,
            Some(effect),
            self,
        )
    }

    /// Render ordinary ordered FBO work and publish its raw result through
    /// the presenter color conversion, without a sampled-effect pass.
    pub fn try_batch_plain(
        &self,
        initial: &crate::scene::Texture,
        sources: &[&crate::scene::Texture],
        draws: &[crate::vulkan_rgba_batch::RgbaBatchDraw<'_>],
    ) -> Option<ResidentGuestImage> {
        self.shared_batch
            .as_ref()?
            .lock()
            .ok()?
            .try_resident_image(initial, sources, draws, None, self)
    }

    pub(crate) fn record_batch_texture(
        &self,
        owner: &Arc<wgpu::Device>,
        encoder: &mut wgpu::CommandEncoder,
        raw: &wgpu::Texture,
        size: [u32; 2],
    ) -> Option<ResidentGuestImage> {
        if !Arc::ptr_eq(&self.device, owner)
            || raw.format() != RAW
            || !raw.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
        {
            return None;
        }
        let source_view = raw.create_view(&Default::default());

        let texture = create(
            &self.device,
            size,
            PRESENT,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let view = texture.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&source_view),
            }],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        Some(ResidentGuestImage {
            fallback: Default::default(),
            recover: Default::default(),
            owner: self.device.clone(),
            _texture: texture,
            view,
            size: size,
        })
    }

    /// Queue order is the dependency. Production should not fence or map.
    pub fn submit_before_publish(&self, encoder: wgpu::CommandEncoder) {
        self.queue.submit([encoder.finish()]);
    }

    /// Pass the exact Arc held by the egui renderer's device. The caller
    /// owns this ID and must free it when replacing/discarding the resident
    /// artwork; reuse IDs over redraws of the same immutable texture.
    pub fn register_resident(
        device: &Arc<wgpu::Device>,
        renderer: &mut egui_wgpu::Renderer,
        image: &ResidentGuestImage,
        sampler: wgpu::SamplerDescriptor<'_>,
    ) -> Option<egui::TextureId> {
        if !Arc::ptr_eq(device, &image.owner) {
            return None;
        }
        Some(renderer.register_native_texture_with_sampler_options(device, &image.view, sampler))
    }
}
fn create(
    device: &wgpu::Device,
    size: [u32; 2],
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const W: u32 = 17;
    const H: u32 = 11;
    const COLORS: [[u8; 4]; 4] = [
        [247, 11, 101, 0],
        [198, 60, 37, 93],
        [17, 136, 229, 169],
        [135, 201, 97, 255],
    ];
    const PRODUCER: &str = r#"
    @vertex fn vs(@builtin(vertex_index) i:u32)->@builtin(position) vec4<f32>{
      var p=vec2<f32>(-1.0,-1.0);
      if i==1u {p=vec2<f32>(3.0,-1.0);}
      if i==2u {p=vec2<f32>(-1.0,3.0);}
      return vec4<f32>(p,0.0,1.0);
    }
    @fragment fn fs(@builtin(position) p:vec4<f32>)->@location(0) vec4<f32>{
       if p.x<8.0 && p.y<5.0 {return vec4<f32>(247.0,11.0,101.0,0.0)/255.0;}
       if p.x>=8.0 && p.y<5.0 {return vec4<f32>(198.0,60.0,37.0,93.0)/255.0;}
       if p.x<8.0 {return vec4<f32>(17.0,136.0,229.0,169.0)/255.0;}
       return vec4<f32>(135.0,201.0,97.0,255.0)/255.0;
    }"#;
    fn target(
        gpu: &SharedPresentGpu,
        renderer: &mut egui_wgpu::Renderer,
        id: egui::TextureId,
        format: wgpu::TextureFormat,
    ) -> Vec<u8> {
        let target = create(
            &gpu.device,
            [W, H],
            format,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let view = target.create_view(&Default::default());
        let mut mesh = egui::Mesh::with_texture(id);
        let logical = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(W as f32, H as f32));
        mesh.add_rect_with_uv(
            logical,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
            egui::Color32::WHITE,
        );
        let primitives = [egui::ClippedPrimitive {
            clip_rect: logical,
            primitive: egui::epaint::Primitive::Mesh(mesh),
        }];
        let desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [W, H],
            pixels_per_point: 1.,
        };
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        let extra = renderer.update_buffers(&gpu.device, &gpu.queue, &mut enc, &primitives, &desc);
        assert!(extra.is_empty());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.11,
                            g: 0.22,
                            b: 0.17,
                            a: 1.,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
            });
            renderer.render(&mut pass, &primitives, &desc);
        }
        let stride = 256u32;
        let copy = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride * H),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &copy,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(H),
                },
            },
            wgpu::Extent3d {
                width: W,
                height: H,
                depth_or_array_layers: 1,
            },
        );
        let submission = gpu.queue.submit([enc.finish()]);
        let slice = copy.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        gpu.device
            .poll(wgpu::Maintain::WaitForSubmissionIndex(submission));
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range();
        let out = data
            .chunks_exact(stride as usize)
            .flat_map(|row| row[..W as usize * 4].iter().copied())
            .collect();
        drop(data);
        copy.unmap();
        out
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn native_plain_fbo_matches_cpu_upload_without_touching_raw_alpha_or_order() {
        use crate::scene::{Texture, Vertex};
        use crate::vulkan_rgba_batch::RgbaBatchDraw;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let inst = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter =
            pollster::block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .unwrap();
        let (dev, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: None,
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
            },
            None,
        ))
        .unwrap();
        let dev = Arc::new(dev);
        let queue = Arc::new(queue);
        let gpu = SharedPresentGpu::new(dev.clone(), queue);
        let initial = Texture {
            size: [W as usize, H as usize],
            rgba: [30, 40, 50, 123].repeat((W * H) as usize),
        };
        let source_cpu = Texture {
            size: [W as usize, H as usize],
            rgba: (0..W * H)
                .flat_map(|i| COLORS[usize::from(i % W >= 8) + 2 * usize::from(i / W >= 5)])
                .collect(),
        };
        let raw_source_copy = source_cpu.clone();
        let verts =
            [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| Vertex {
                pos,
                uv: pos,
                color: [255; 4],
            });
        let draws = [RgbaBatchDraw {
            source: 0,
            vertices: &verts,
            scissor: None,
            blend: 0,
            wrap: [0x812f; 2],
            linear: false,
        }];
        let raw = gpu
            .shared_batch
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .try_draw_batch(&initial, &[&source_cpu], &draws)
            .expect("reference raw GPU readback");
        let tuple = |x: usize, y: usize| &raw.rgba[(y * W as usize + x) * 4..][..4];
        // Guest target raw row zero is the bottom raster row.
        assert_eq!(tuple(0, 0), COLORS[2]);
        assert_eq!(tuple(W as usize - 1, 0), COLORS[3]);
        assert_eq!(tuple(0, H as usize - 1), COLORS[0]);
        assert_eq!(tuple(W as usize - 1, H as usize - 1), COLORS[1]);
        let raw_compare = raw.clone();
        let uses = Arc::new(AtomicUsize::new(0));
        let recover_uses = uses.clone();
        let image = gpu
            .try_batch_plain(&initial, &[&source_cpu], &draws)
            .expect("resident plain texture")
            .with_fallback(move || {
                recover_uses.fetch_add(1, Ordering::Relaxed);
                Some(raw)
            });
        let mut renderer =
            egui_wgpu::Renderer::new(&dev, wgpu::TextureFormat::Bgra8UnormSrgb, None, 1);
        let sampler = wgpu::SamplerDescriptor {
            min_filter: wgpu::FilterMode::Nearest,
            mag_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        };
        let id = SharedPresentGpu::register_resident(&dev, &mut renderer, &image, sampler).unwrap();
        let actual = target(&gpu, &mut renderer, id, wgpu::TextureFormat::Bgra8UnormSrgb);
        assert_eq!(uses.load(Ordering::Relaxed), 0);
        let expect = egui::ColorImage::from_rgba_unmultiplied(raw_compare.size, &raw_compare.rgba);
        let cpu_id = egui::TextureId::Managed(7);
        renderer.update_texture(
            &dev,
            &gpu.queue,
            cpu_id,
            &egui::epaint::ImageDelta::full(expect, egui::TextureOptions::NEAREST),
        );
        let expected = target(
            &gpu,
            &mut renderer,
            cpu_id,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        );
        let max = actual
            .into_iter()
            .zip(expected)
            .map(|(a, b)| a.abs_diff(b))
            .max()
            .unwrap();
        eprintln!("plain retained FBO versus guest raw upload difference: {max}");
        assert!(max <= 1);
        let observed = image.cpu_fallback().expect("explicit raw fallback");
        assert_eq!(observed.as_ref(), &raw_compare);
        assert!(Arc::ptr_eq(observed, image.cpu_fallback().unwrap()));
        assert_eq!(uses.load(Ordering::Relaxed), 1);
        assert_eq!(source_cpu, raw_source_copy);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn native_gpu_frame_handoff_matches_cpu_premultiply_in_egui() {
        let inst = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter =
            pollster::block_on(inst.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .unwrap();
        eprintln!(
            "resident presentation fixture device: {:?}",
            adapter.get_info()
        );
        let (dev, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: None,
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
            },
            None,
        ))
        .unwrap();
        let dev = Arc::new(dev);
        let queue = Arc::new(queue);
        let gpu = Arc::new(SharedPresentGpu::new(dev.clone(), queue));
        // The real guarded producer submits its batch/effect/premultiply
        // chain as one native image with no observation until presented.
        use crate::scene::{Texture, Vertex};
        use crate::vulkan_rgba_batch::{ResidentSampleEffect, RgbaBatchDraw};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let raw_cpu = Texture {
            size: [W as usize, H as usize],
            rgba: [30, 40, 50, 123].repeat((W * H) as usize),
        };
        let source_cpu = Texture {
            size: [2, 2],
            rgba: [181, 75, 129, 255].repeat(4),
        };
        let vertices =
            [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]].map(|pos| Vertex {
                pos,
                uv: pos,
                color: [255; 4],
            });
        let draws = [RgbaBatchDraw {
            source: 0,
            vertices: &vertices,
            scissor: None,
            blend: 0,
            wrap: [0x812f; 2],
            linear: true,
        }];
        let effect = ResidentSampleEffect {
            edges: [0., 0.2, 0.8, 1.],
            time: 1.6,
            waves: 14.,
            center: 0.3,
            max_distance: 1.,
            strength: [0.02, 0.03],
            chromatic: [0.006, 0.],
            invert_color: [0.; 3],
            aspect: 1.8,
            aspect_inv: 1. / 1.8,
            scale_inv: [1.; 2],
            axis_y: true,
            dual: false,
            reverse: false,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let cloned = calls.clone();
        let recovered = Arc::new(
            gpu.try_batch_effect(&raw_cpu, &[&source_cpu], &draws, &effect)
                .expect("shared Vulkan batch to resident surface")
                .with_fallback(move || {
                    cloned.fetch_add(1, Ordering::Relaxed);
                    Some(Texture {
                        size: [1, 1],
                        rgba: vec![181, 75, 129, 255],
                    })
                }),
        );
        assert!(recovered.has_fallback());
        let mut native = egui_wgpu::Renderer::new(&dev, wgpu::TextureFormat::Bgra8Unorm, None, 1);
        let id =
            SharedPresentGpu::register_resident(&dev, &mut native, &recovered, Default::default())
                .unwrap();
        let pixels = target(&gpu, &mut native, id, wgpu::TextureFormat::Bgra8Unorm);
        let relevant = &pixels[26 * 4..26 * 4 + 4];
        assert!(relevant
            .iter()
            .zip([129u8, 75, 181, 255])
            .all(|(&a, b)| a.abs_diff(b) <= 1));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(Arc::ptr_eq(
            recovered.cpu_fallback().unwrap(),
            recovered.cpu_fallback().unwrap()
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let raw = gpu.raw_image([W, H]).unwrap();
        assert!(gpu.raw_image([0, H]).is_none());
        let raw_view = raw.render_view();
        let modl = dev.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(PRODUCER.into()),
        });
        let pipe = dev.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            vertex: wgpu::VertexState {
                module: &modl,
                entry_point: "vs",
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &modl,
                entry_point: "fs",
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: RAW,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
        });
        let mut enc = dev.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &raw_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
            });
            pass.set_pipeline(&pipe);
            pass.draw(0..3, 0..1);
        }
        let resident = gpu
            .record_present_image(&mut enc, &raw)
            .expect("same device");
        gpu.submit_before_publish(enc);
        assert_eq!(resident.size, [W, H]);
        let resident = Arc::new(resident);
        let mailbox = crate::FrameMailbox::default();
        assert!(mailbox.present_gpu().is_none());
        mailbox.set_present_gpu(Some(gpu.clone()));
        let sender = mailbox.clone();
        let image = resident.clone();
        let producer = std::thread::spawn(move || {
            use crate::scene::{Draw, Rect, SceneNode, Texture};
            assert!(sender.present_gpu().is_some());
            sender.publish(crate::GuestFrameUpdate {
                scene: SceneNode::Surface {
                    frame: Rect {
                        x: 0.,
                        y: 0.,
                        width: W as f32,
                        height: H as f32,
                    },
                    clear: [0.; 4],
                    draws: Arc::new(vec![Draw {
                        vertices: Vec::new(),
                        texture: Some(Arc::new(Texture {
                            size: [1, 1],
                            rgba: vec![0; 4],
                        })),
                        resident: Some(image),
                        sampler: None,
                        additive: false,
                    }]),
                },
                sequence: 1,
                produced_at: std::time::Instant::now(),
                callback_time: std::time::Duration::ZERO,
            });
        });
        producer.join().unwrap();
        let frame = mailbox.take_for_redraw().unwrap();
        let mut cache = crate::guest_texture::GuestTextures::default();
        let mut renderer = egui_wgpu::Renderer::new(&dev, wgpu::TextureFormat::Bgra8Unorm, None, 1);
        cache.prepare(Some(&frame.scene), &dev, &gpu.queue, &mut renderer);
        let crate::scene::SceneNode::Surface { draws, .. } = &frame.scene else {
            unreachable!()
        };
        assert!(cache
            .resident_id(draws[0].resident.as_ref(), None)
            .is_some());
        assert!(mailbox.take_for_redraw().is_none());
        mailbox.set_present_gpu(None);
        assert!(mailbox.present_gpu().is_none());

        let cpu_pixels = (0..W * H)
            .flat_map(|i| {
                let x = i % W;
                let y = i / W;
                COLORS[usize::from(x >= 8) + 2 * usize::from(y >= 5)]
            })
            .collect::<Vec<_>>();
        let cpu = egui::ColorImage::from_rgba_unmultiplied([W as usize, H as usize], &cpu_pixels);
        for format in [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ] {
            let mut renderer = egui_wgpu::Renderer::new(&dev, format, None, 1);
            let id = SharedPresentGpu::register_resident(
                &dev,
                &mut renderer,
                &resident,
                wgpu::SamplerDescriptor {
                    min_filter: wgpu::FilterMode::Nearest,
                    mag_filter: wgpu::FilterMode::Nearest,
                    ..Default::default()
                },
            )
            .unwrap();
            let got = target(&gpu, &mut renderer, id, format);
            renderer.free_texture(&id);
            let cpu_id = egui::TextureId::Managed(1);
            renderer.update_texture(
                &dev,
                &gpu.queue,
                cpu_id,
                &egui::epaint::ImageDelta::full(cpu.clone(), egui::TextureOptions::NEAREST),
            );
            let expect = target(&gpu, &mut renderer, cpu_id, format);
            assert_eq!(got.len(), expect.len());
            let max = got
                .iter()
                .zip(&expect)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap();
            eprintln!(
                "{format:?}: CPU upload vs GPU resident presentation max channel error {max}"
            );
            assert!(max <= 1);
        }
    }
}
