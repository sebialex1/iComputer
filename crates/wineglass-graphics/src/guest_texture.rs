//! WGPU image bindings with genuine per-axis GLES sampler addressing.
//! Egui's managed TextureOptions has only one shared wrap mode.
use crate::scene::{SceneNode, Texture, TextureFilter, TextureSampler, TextureWrap};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

const MAX_IMAGES: usize = 128;
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;

fn sampler_descriptor(input: TextureSampler) -> wgpu::SamplerDescriptor<'static> {
    let wrap = |mode| match mode {
        TextureWrap::ClampToEdge => wgpu::AddressMode::ClampToEdge,
        TextureWrap::Repeat => wgpu::AddressMode::Repeat,
        TextureWrap::MirrorRepeat => wgpu::AddressMode::MirrorRepeat,
    };
    let filter = |mode| match mode {
        TextureFilter::Nearest => wgpu::FilterMode::Nearest,
        TextureFilter::Linear => wgpu::FilterMode::Linear,
    };
    wgpu::SamplerDescriptor {
        address_mode_u: wrap(input.wrap[0]),
        address_mode_v: wrap(input.wrap[1]),
        min_filter: filter(input.min),
        mag_filter: filter(input.mag),
        lod_max_clamp: 0.0, // Retained textures presently have only level zero.
        ..Default::default()
    }
}

struct Image {
    source: Weak<Texture>,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    sampler_ids: HashMap<TextureSampler, egui::TextureId>,
    bytes: usize,
}

struct ResidentBinding {
    source: Weak<crate::resident_present::ResidentGuestImage>,
    id: egui::TextureId,
}

#[derive(Default)]
pub(crate) struct GuestTextures {
    images: HashMap<usize, Image>,
    resident: HashMap<(usize, TextureSampler), ResidentBinding>,
    bytes: usize,
}

impl GuestTextures {
    pub(crate) fn prepare(
        &mut self,
        scene: Option<&SceneNode>,
        device: &Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
    ) {
        self.images.retain(|_, image| {
            if image.source.strong_count() != 0 {
                return true;
            }
            self.bytes -= image.bytes;
            for id in image.sampler_ids.values() {
                renderer.free_texture(id);
            }
            false
        });
        self.resident.retain(|_, binding| {
            if binding.source.strong_count() != 0 {
                return true;
            }
            renderer.free_texture(&binding.id);
            false
        });
        if let Some(scene) = scene {
            self.visit(scene, device, queue, renderer);
        }
    }

    fn visit(
        &mut self,
        scene: &SceneNode,
        device: &Arc<wgpu::Device>,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
    ) {
        match scene {
            SceneNode::Surface { draws, .. } => {
                for draw in draws.iter() {
                    if let Some(resident) = &draw.resident {
                        // Only accept GPU views when a real CPU fallback is
                        // attached, until guest producer device recovery is wired.
                        if (draw.texture.is_some() || resident.has_fallback())
                            && self.resident.len() < 16
                        {
                            let sampler = draw.sampler.unwrap_or(TextureSampler::LEGACY);
                            let key = (Arc::as_ptr(resident) as usize, sampler);
                            if !self.resident.contains_key(&key) {
                                if let Some(id) =
                                    crate::resident_present::SharedPresentGpu::register_resident(
                                        device,
                                        renderer,
                                        resident,
                                        sampler_descriptor(sampler),
                                    )
                                {
                                    self.resident.insert(
                                        key,
                                        ResidentBinding {
                                            source: Arc::downgrade(resident),
                                            id,
                                        },
                                    );
                                }
                            }
                        }
                    }

                    if self
                        .resident_id(draw.resident.as_ref(), draw.sampler)
                        .is_some()
                    {
                        continue; // Do not upload a CPU fallback while the resident binding works.
                    }
                    if let (Some(texture), Some(sampler)) = (&draw.texture, draw.sampler) {
                        if sampler != TextureSampler::LEGACY {
                            self.ensure(texture, sampler, device, queue, renderer);
                        }
                    }
                }
            }
            SceneNode::View { children, .. } => {
                for child in children {
                    self.visit(child, device, queue, renderer);
                }
            }
            _ => {}
        }
    }

    fn ensure(
        &mut self,
        source: &Arc<Texture>,
        sampler: TextureSampler,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut egui_wgpu::Renderer,
    ) {
        let key = Arc::as_ptr(source) as usize;
        if !self.images.contains_key(&key) {
            let [w, h] = source.size;
            let Some(bytes) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
                return;
            };
            let max_axis = device.limits().max_texture_dimension_2d as usize;
            if w == 0
                || h == 0
                || w > max_axis
                || h > max_axis
                || bytes != source.rgba.len()
                || bytes > MAX_IMAGE_BYTES - self.bytes
                || self.images.len() >= MAX_IMAGES
            {
                return;
            }
            let width = w as u32;
            let height = h as u32;
            let size = wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("guest-level-zero-texture"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            // Same premultiplied sRGBA encoding as managed egui textures.
            let mut premultiplied = Vec::with_capacity(bytes);
            for p in source.rgba.chunks_exact(4) {
                premultiplied.extend_from_slice(
                    &egui::Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]).to_array(),
                );
            }
            queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &premultiplied,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                size,
            );
            let view = texture.create_view(&Default::default());
            self.images.insert(
                key,
                Image {
                    source: Arc::downgrade(source),
                    _texture: texture,
                    view,
                    sampler_ids: HashMap::new(),
                    bytes,
                },
            );
            self.bytes += bytes;
        }
        let image = self.images.get_mut(&key).unwrap();
        image.sampler_ids.entry(sampler).or_insert_with(|| {
            renderer.register_native_texture_with_sampler_options(
                device,
                &image.view,
                sampler_descriptor(sampler),
            )
        });
    }

    pub(crate) fn resident_id(
        &self,
        source: Option<&Arc<crate::resident_present::ResidentGuestImage>>,
        sampler: Option<TextureSampler>,
    ) -> Option<egui::TextureId> {
        let key = (
            Arc::as_ptr(source?) as usize,
            sampler.unwrap_or(TextureSampler::LEGACY),
        );
        self.resident.get(&key).map(|binding| binding.id)
    }

    pub(crate) fn id(
        &self,
        source: &Arc<Texture>,
        sampler: Option<TextureSampler>,
    ) -> Option<egui::TextureId> {
        self.images
            .get(&(Arc::as_ptr(source) as usize))?
            .sampler_ids
            .get(&sampler?)
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_texture_descriptor_preserves_independent_axes_and_filters() {
        let s = sampler_descriptor(TextureSampler {
            wrap: [TextureWrap::Repeat, TextureWrap::MirrorRepeat],
            min: TextureFilter::Nearest,
            mag: TextureFilter::Linear,
        });
        assert_eq!(s.address_mode_u, wgpu::AddressMode::Repeat);
        assert_eq!(s.address_mode_v, wgpu::AddressMode::MirrorRepeat);
        assert_eq!(s.min_filter, wgpu::FilterMode::Nearest);
        assert_eq!(s.mag_filter, wgpu::FilterMode::Linear);
    }

    #[test]
    #[ignore = "requires a Vulkan device; run explicitly on a graphics workstation"]
    fn native_texture_repeat_and_mirror_draw_real_tiles_not_edge_texels() {
        use crate::scene::{Draw, Rect, Vertex};
        use crate::{render_offscreen_rgba, ShellConfig, ShellMode};
        use std::sync::Mutex;
        const RED: [u8; 4] = [255, 0, 0, 255];
        const GREEN: [u8; 4] = [0, 255, 0, 255];
        const BLUE: [u8; 4] = [0, 0, 255, 255];
        const YELLOW: [u8; 4] = [255, 255, 0, 255];

        let texture = Arc::new(Texture {
            size: [2, 2],
            rgba: [RED, GREEN, BLUE, YELLOW].concat(),
        });
        let tile = |x, wrap| Draw {
            vertices: [[0., 0.], [1., 0.], [1., 1.], [0., 0.], [1., 1.], [0., 1.]]
                .map(|[a, b]| Vertex {
                    pos: [x + a * 0.5, b],
                    uv: [a * 2., b * 2.],
                    color: [255; 4],
                })
                .to_vec(),
            texture: Some(texture.clone()),
            sampler: Some(TextureSampler {
                wrap,
                min: TextureFilter::Nearest,
                mag: TextureFilter::Nearest,
            }),
            resident: None,
            additive: false,
        };
        let scene = SceneNode::Surface {
            frame: Rect {
                x: 0.,
                y: 0.,
                width: 64.,
                height: 64.,
            },
            clear: [0., 0., 0., 1.],
            draws: Arc::new(vec![
                tile(0., [TextureWrap::Repeat, TextureWrap::MirrorRepeat]),
                tile(0.5, [TextureWrap::ClampToEdge; 2]),
            ]),
        };
        let config = ShellConfig {
            title: "Native sampler fixture".into(),
            subtitle: String::new(),
            mode: ShellMode::GuestScene {
                hide_status: true,
                scene,
                on_action: Arc::new(Mutex::new(|_: &str| None)),
                on_text: None,
                missing_imports: Vec::new(),
                last_stub: None,
            },
        };
        let bytes = render_offscreen_rgba(config, 64, 64, true).unwrap();
        let px = |x: usize, y: usize| -> [u8; 4] {
            bytes[(y * 64 + x) * 4..(y * 64 + x + 1) * 4]
                .try_into()
                .unwrap()
        };
        let row = |y| [4usize, 12, 20, 28].map(|x| px(x, y));
        assert_eq!(row(8), [RED, GREEN, RED, GREEN]);
        assert_eq!(row(24), [BLUE, YELLOW, BLUE, YELLOW]);
        assert_eq!(row(40), [BLUE, YELLOW, BLUE, YELLOW]);
        assert_eq!(row(56), [RED, GREEN, RED, GREEN]);
        assert_eq!(
            [px(52, 8), px(60, 8), px(52, 56), px(60, 56)],
            [GREEN, GREEN, YELLOW, YELLOW]
        );
    }
}
