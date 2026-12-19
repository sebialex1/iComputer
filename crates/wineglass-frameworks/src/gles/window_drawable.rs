//! Validated geometry and identity for the retained renderer's real RGBA8
//! window surface. This registry does not implement framebuffer completeness
//! or allocate a second/offscreen rendering backend.

use std::collections::HashMap;

const MAX_AXIS: f64 = 4096.0; // The GLES bridge's reported renderbuffer limit.
const MAX_WINDOW_RENDERBUFFERS: usize = 32;

/// A stable renderbuffer object identity, not merely a recyclable GL name.
/// Obtain the generation from the owner of the actual GL object. Both
/// components must be nonzero for an application-created renderbuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct RenderbufferId {
    pub(super) name: u32,
    pub(super) generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DrawableError {
    InvalidIdentity,
    InvalidExtent,
    LimitExceeded,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct DrawableExtent {
    /// Logical UIKit points: scene frame and input conversion use these.
    pub(super) logical: [f32; 2],
    /// Physical pixels: GL viewport conversion and renderbuffer queries use these.
    pub(super) pixels: [u32; 2],
    pub(super) scale: f64,
}

impl DrawableExtent {
    pub(super) fn new(logical: [f32; 2], scale: f64) -> Result<Self, DrawableError> {
        if !scale.is_finite() || scale <= 0.0 {
            return Err(DrawableError::InvalidExtent);
        }
        let mut pixels = [0; 2];
        for (out, points) in pixels.iter_mut().zip(logical) {
            if !points.is_finite() || points <= 0.0 {
                return Err(DrawableError::InvalidExtent);
            }
            let scaled = (f64::from(points) * scale).round();
            if !scaled.is_finite() || scaled > MAX_AXIS {
                return Err(DrawableError::LimitExceeded);
            }
            if scaled < 1.0 {
                return Err(DrawableError::InvalidExtent);
            }
            *out = scaled as u32;
        }
        Ok(Self {
            logical,
            pixels,
            scale,
        })
    }
}

/// One context's known window drawable sources. The default drawable exists
/// only after the caller associates the real host surface.
#[derive(Clone, Debug, Default)]
pub(super) struct WindowDrawables {
    default: Option<DrawableExtent>,
    named: HashMap<RenderbufferId, WindowDrawable>,
}

impl WindowDrawables {
    pub(super) fn set_default(&mut self, extent: DrawableExtent) {
        self.default = Some(extent);
    }

    /// The caller checks that the layer belongs to `view`, the renderbuffer
    /// is real and bound, and the layer requests the actual RGBA8 host path.
    /// Resizing replaces geometry atomically, after validation.
    pub(super) fn store_rgba8(
        &mut self,
        renderbuffer: RenderbufferId,
        layer: u64,
        view: u64,
        logical: [f32; 2],
        scale: f64,
    ) -> Result<DrawableExtent, DrawableError> {
        if renderbuffer.name == 0 || renderbuffer.generation == 0 || layer == 0 || view == 0 {
            return Err(DrawableError::InvalidIdentity);
        }
        let extent = DrawableExtent::new(logical, scale)?;
        if self.named.len() >= MAX_WINDOW_RENDERBUFFERS && !self.named.contains_key(&renderbuffer) {
            return Err(DrawableError::LimitExceeded);
        }
        self.named.insert(
            renderbuffer,
            WindowDrawable {
                layer,
                view,
                extent,
            },
        );
        Ok(extent)
    }

    /// A named FBO is recognized only if its authoritative COLOR_ATTACHMENT0
    /// is this exact renderbuffer object. Texture attachments must supply None.
    /// This does not certify the status of other framebuffer attachments.
    pub(super) fn extent_for_draw(
        &self,
        framebuffer: u32,
        color: Option<RenderbufferId>,
    ) -> Option<DrawableExtent> {
        if framebuffer == 0 {
            self.default
        } else {
            Some(self.named.get(&color?)?.extent)
        }
    }

    /// For presentRenderbuffer: or renderbuffer queries, use the actual bound
    /// renderbuffer identity, not the most recently allocated window size.
    pub(super) fn presentable(&self, renderbuffer: RenderbufferId) -> Option<WindowDrawable> {
        self.named.get(&renderbuffer).copied()
    }

    /// Delete, or invalidate before replacing this store with non-drawable
    /// glRenderbufferStorage. A reused name does not inherit the old record.
    pub(super) fn delete_renderbuffer(&mut self, renderbuffer: RenderbufferId) {
        self.named.remove(&renderbuffer);
    }

    pub(super) fn delete_layer(&mut self, layer: u64) {
        self.named.retain(|_, drawable| drawable.layer != layer);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct WindowDrawable {
    pub(super) layer: u64,
    pub(super) view: u64,
    pub(super) extent: DrawableExtent,
}

impl WindowDrawable {
    pub(super) fn renderbuffer_parameter(self, pname: u32) -> Option<u32> {
        Some(match pname {
            0x8d42 => self.extent.pixels[0], // RENDERBUFFER_WIDTH
            0x8d43 => self.extent.pixels[1], // RENDERBUFFER_HEIGHT
            0x8d44 => 0x8058,                // RENDERBUFFER_INTERNAL_FORMAT = RGBA8
            0x8d50..=0x8d53 => 8,            // RENDERBUFFER_{RED,GREEN,BLUE,ALPHA}_SIZE
            0x8d54 | 0x8d55 => 0,            // No depth or stencil storage in the color drawable.
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rb(name: u32, generation: u64) -> RenderbufferId {
        RenderbufferId { name, generation }
    }

    #[test]
    fn native_scale_changes_only_the_physical_extent() {
        let logical = [844.0, 390.0];
        let one = DrawableExtent::new(logical, 1.0).unwrap();
        let two = DrawableExtent::new(logical, 2.0).unwrap();
        assert_eq!(one.pixels, [844, 390]);
        assert_eq!(two.pixels, [1688, 780]);
        assert_eq!(two.logical, one.logical);
        assert_eq!(two.scale, 2.0);
        let fraction = DrawableExtent::new([390.5, 400.25], 2.0).unwrap();
        assert_eq!(fraction.pixels, [781, 801]);
    }

    #[test]
    fn draw_and_presentation_require_real_matching_identities() {
        let mut drawables = WindowDrawables::default();
        assert_eq!(drawables.extent_for_draw(0, None), None);
        drawables.set_default(DrawableExtent::new([390.0, 844.0], 1.0).unwrap());
        let target = rb(9, 17);
        let extent = drawables
            .store_rgba8(target, 100, 25, [844.0, 390.0], 2.0)
            .unwrap();
        assert_eq!(
            drawables.extent_for_draw(0, None).unwrap().pixels,
            [390, 844]
        );
        assert_eq!(drawables.extent_for_draw(7, Some(target)), Some(extent));
        assert_eq!(drawables.extent_for_draw(7, None), None); // E.g. an offscreen texture.
        assert_eq!(drawables.extent_for_draw(7, Some(rb(9, 18))), None);
        assert_eq!(drawables.presentable(rb(0, 0)), None);
        let drawable = drawables.presentable(target).unwrap();
        assert_eq!((drawable.layer, drawable.view), (100, 25));
        assert_eq!(drawable.renderbuffer_parameter(0x8d42), Some(1688));
        assert_eq!(drawable.renderbuffer_parameter(0x8d43), Some(780));
        assert_eq!(drawable.renderbuffer_parameter(0x8d44), Some(0x8058));
        assert_eq!(drawable.renderbuffer_parameter(0x8d53), Some(8));
        assert_eq!(drawable.renderbuffer_parameter(0x8d54), Some(0));
        assert_eq!(drawable.renderbuffer_parameter(0x1234), None);
        drawables.delete_renderbuffer(target);
        drawables
            .store_rgba8(rb(9, 18), 100, 25, [844.0, 390.0], 1.0)
            .unwrap();
        assert_eq!(drawables.extent_for_draw(7, Some(target)), None);
        assert_eq!(
            drawables.presentable(rb(9, 18)).unwrap().extent.pixels,
            [844, 390]
        );
        drawables.delete_layer(100);
        assert_eq!(drawables.presentable(rb(9, 18)), None);
    }

    #[test]
    fn invalid_resize_does_not_change_the_existing_drawable() {
        let mut drawables = WindowDrawables::default();
        let target = rb(11, 12);
        let extent = drawables
            .store_rgba8(target, 1, 2, [500.0, 200.0], 2.0)
            .unwrap();
        for (logical, scale) in [
            ([0.0, 10.0], 2.0),
            ([-1.0, 10.0], 2.0),
            ([f32::NAN, 10.0], 2.0),
            ([10.0, 10.0], f64::INFINITY),
            ([10.0, 10.0], 0.0),
            ([10.0, 10.0], -2.0),
            ([0.001, 10.0], 2.0),
        ] {
            assert_eq!(
                drawables.store_rgba8(target, 1, 2, logical, scale),
                Err(DrawableError::InvalidExtent)
            );
        }
        assert_eq!(
            drawables.store_rgba8(target, 1, 2, [3000.0, 300.0], 2.0),
            Err(DrawableError::LimitExceeded)
        );
        assert_eq!(
            drawables.store_rgba8(rb(0, 7), 1, 2, [500.0, 200.0], 2.0),
            Err(DrawableError::InvalidIdentity)
        );
        assert_eq!(drawables.presentable(target).unwrap().extent, extent);
    }
}
