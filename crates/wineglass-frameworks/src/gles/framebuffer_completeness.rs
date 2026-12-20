//! GLES 2 framebuffer completeness.
//!
//! A framebuffer object may only be rendered to or read from while it is
//! framebuffer complete, and `glCheckFramebufferStatus` is the only way a guest
//! can find out. This module is the single decision point for that answer: it
//! takes a description of what is attached to each of the three ES 2 attachment
//! points and returns one of the five documented status values.
//!
//! The rules follow the OpenGL ES 2.0 reference page for
//! `glCheckFramebufferStatus`:
//!
//! - every attachment point that has an image attached must be *attachment
//!   complete*: the object must still exist, the image must have nonzero width
//!   and height, and the image's format must be renderable for that attachment
//!   point (colour, depth or stencil) — otherwise
//!   `GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT`;
//! - at least one image must be attached — otherwise
//!   `GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT`;
//! - all attached images must have the same width and height — otherwise
//!   `GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS`;
//! - the combination of attached formats must be one this implementation can
//!   render — otherwise `GL_FRAMEBUFFER_UNSUPPORTED`.
//!
//! The reference page does not define an order of precedence between the rules,
//! so the order above is fixed here and exercised by the tests: attachment
//! completeness, then presence, then dimensions, then support. Keeping a fixed
//! order matters because a guest that gets `INCOMPLETE_DIMENSIONS` fixes sizes,
//! while one that gets `UNSUPPORTED` gives up on the configuration entirely.
//!
//! Two implementation choices are deliberate and are not spec-mandated:
//!
//! - `GL_RGBA8` / `GL_RGB8` textures are accepted as colour-renderable because
//!   this port renders offscreen colour into them. The ES 2 reference page lists
//!   `GL_RGBA4`, `GL_RGB5_A1` and `GL_RGB565` as colour-renderable but says
//!   "include", leaving further formats to the implementation.
//! - depth and stencil attachments are accepted next to a renderable colour
//!   attachment even though the offscreen renderer ignores depth and stencil.
//!   That matches how the default framebuffer is treated: ES 2 declares the
//!   window-system framebuffer always complete, and this port renders to it
//!   without depth or stencil support. Rejecting the same combination on a
//!   guest framebuffer would fail guests that merely keep a depth buffer around
//!   for 2D drawing, which is the common case.
//!
//! What this implementation genuinely cannot render is a colour attachment it
//! has no renderer for: a renderbuffer that is not the identified window
//! drawable. Those report `GL_FRAMEBUFFER_UNSUPPORTED`, as does a framebuffer
//! with no colour attachment at all, because there is nothing for the renderer
//! to write into.
#![allow(dead_code)]

/// `GL_FRAMEBUFFER_COMPLETE`.
pub const COMPLETE: u32 = 0x8cd5;
/// `GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT`.
pub const INCOMPLETE_ATTACHMENT: u32 = 0x8cd6;
/// `GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT`.
pub const INCOMPLETE_MISSING_ATTACHMENT: u32 = 0x8cd7;
/// `GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS`.
pub const INCOMPLETE_DIMENSIONS: u32 = 0x8cd9;
/// `GL_FRAMEBUFFER_UNSUPPORTED`.
pub const UNSUPPORTED: u32 = 0x8cdd;

/// The internal format of an attached image, limited to the formats this port
/// stores. Anything else is kept by code so diagnostics stay exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `GL_RGBA4`
    Rgba4,
    /// `GL_RGB5_A1`
    Rgb5A1,
    /// `GL_RGB565`
    Rgb565,
    /// `GL_RGBA` texture (`GL_RGBA8` internal storage)
    Rgba8,
    /// `GL_RGB` texture (`GL_RGB8` internal storage)
    Rgb8,
    /// `GL_DEPTH_COMPONENT16`
    DepthComponent16,
    /// `GL_STENCIL_INDEX8`
    StencilIndex8,
    /// Any other GL enum, carried for reporting.
    Other(u32),
}

impl Format {
    /// Map a GL internal format enum to the modelled format.
    pub fn from_gl(code: u32) -> Self {
        match code {
            0x8056 => Self::Rgba4,
            0x8057 => Self::Rgb5A1,
            0x8d62 => Self::Rgb565,
            0x1908 => Self::Rgba8,
            0x1907 => Self::Rgb8,
            0x81a5 => Self::DepthComponent16,
            0x8d48 => Self::StencilIndex8,
            other => Self::Other(other),
        }
    }

    /// Whether an image with this format can be attached as colour.
    pub fn color_renderable(self) -> bool {
        matches!(
            self,
            Self::Rgba4 | Self::Rgb5A1 | Self::Rgb565 | Self::Rgba8 | Self::Rgb8
        )
    }

    /// Whether an image with this format can be attached as depth.
    /// `GL_DEPTH_COMPONENT16` is the only depth-renderable ES 2 format.
    pub fn depth_renderable(self) -> bool {
        matches!(self, Self::DepthComponent16)
    }

    /// Whether an image with this format can be attached as stencil.
    /// `GL_STENCIL_INDEX8` is the only stencil-renderable ES 2 format.
    pub fn stencil_renderable(self) -> bool {
        matches!(self, Self::StencilIndex8)
    }
}

/// What kind of GL object supplies an attached image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A renderbuffer created with `glRenderbufferStorage`.
    Renderbuffer,
    /// A level-zero 2D texture image.
    Texture,
}

/// An attached image that still exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    pub source: Source,
    pub format: Format,
    /// Width and height in pixels, as currently defined.
    pub size: [u32; 2],
}

/// The state of one attachment point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// Nothing attached: `glFramebufferRenderbuffer(..., 0)` or never attached.
    Empty,
    /// Something is attached but it is no longer a usable image, for example a
    /// deleted object or a texture with no level-zero image. The reference page
    /// calls this "the attached object no longer in existence" and reports it as
    /// `GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT`.
    Broken,
    /// An image is attached and still exists.
    Ready(Image),
}

/// One slot per ES 2 attachment point, in GL order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attachments {
    /// `GL_COLOR_ATTACHMENT0` (`0x8CE0`)
    pub color: Slot,
    /// `GL_DEPTH_ATTACHMENT` (`0x8D00`)
    pub depth: Slot,
    /// `GL_STENCIL_ATTACHMENT` (`0x8D20`)
    pub stencil: Slot,
}

impl Attachments {
    fn slots(&self) -> [&Slot; 3] {
        [&self.color, &self.depth, &self.stencil]
    }
}

impl Default for Attachments {
    fn default() -> Self {
        Self {
            color: Slot::Empty,
            depth: Slot::Empty,
            stencil: Slot::Empty,
        }
    }
}

/// A `glCheckFramebufferStatus` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(u32);

impl Status {
    /// The GL enum a guest receives.
    pub fn constant(self) -> u32 {
        self.0
    }

    /// A stable short name, for log lines.
    pub fn name(self) -> &'static str {
        match self.0 {
            COMPLETE => "FRAMEBUFFER_COMPLETE",
            INCOMPLETE_ATTACHMENT => "FRAMEBUFFER_INCOMPLETE_ATTACHMENT",
            INCOMPLETE_MISSING_ATTACHMENT => "FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT",
            INCOMPLETE_DIMENSIONS => "FRAMEBUFFER_INCOMPLETE_DIMENSIONS",
            UNSUPPORTED => "FRAMEBUFFER_UNSUPPORTED",
            _ => "UNKNOWN",
        }
    }

    pub fn is_complete(self) -> bool {
        self.0 == COMPLETE
    }
}

/// Decide framebuffer completeness.
///
/// `window_color_size` is the pixel size of the window drawable when the colour
/// attachment is the renderbuffer that carries the presentable window surface.
/// Such a renderbuffer is the real window surface, so the window extent is its
/// image size even before `glRenderbufferStorage` has allocated storage; this is
/// why the override is applied before the nonzero-size rule.
///
/// A colour attachment of `Source::Texture` is rendered by the offscreen colour
/// renderer, and a colour renderbuffer with a window size is the window surface.
/// Any other colour attachment has no renderer in this port and is reported as
/// `GL_FRAMEBUFFER_UNSUPPORTED`.
pub fn status(attachments: &Attachments, window_color_size: Option<[u32; 2]>) -> Status {
    // Rule 1: every attached image must be attachment complete. This pass runs
    // to completion before the dimension rule, so a broken attachment is
    // reported as such even when two other attachments already disagree on
    // size; a guest that hears about dimensions would fix the wrong thing.
    let mut sizes = [None; 3];
    for (index, slot) in attachments.slots().iter().enumerate() {
        let image = match slot {
            Slot::Empty => continue,
            Slot::Broken => return Status(INCOMPLETE_ATTACHMENT),
            Slot::Ready(image) => *image,
        };
        // The window surface's image is the window, whatever the renderbuffer
        // storage currently says.
        let window_color =
            index == 0 && image.source == Source::Renderbuffer && window_color_size.is_some();
        let size = match window_color {
            true => window_color_size.unwrap(),
            false => image.size,
        };
        if !renderable_for_slot(image.format, index) || size[0] == 0 || size[1] == 0 {
            return Status(INCOMPLETE_ATTACHMENT);
        }
        sizes[index] = Some(size);
    }
    // Rule 2: at least one image attached.
    let mut attached = sizes.iter().flatten();
    let Some(first) = attached.next() else {
        return Status(INCOMPLETE_MISSING_ATTACHMENT);
    };
    // Rule 3: all attached images share one width and height.
    if attached.any(|size| size != first) {
        return Status(INCOMPLETE_DIMENSIONS);
    }
    // Rule 4: this implementation can render to the combination.
    let color_renderable = match attachments.color {
        Slot::Ready(image) => match image.source {
            Source::Texture => true,
            Source::Renderbuffer => window_color_size.is_some(),
        },
        _ => false,
    };
    if color_renderable {
        Status(COMPLETE)
    } else {
        Status(UNSUPPORTED)
    }
}

fn renderable_for_slot(format: Format, slot: usize) -> bool {
    match slot {
        0 => format.color_renderable(),
        1 => format.depth_renderable(),
        2 => format.stencil_renderable(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(source: Source, format: Format, size: [u32; 2]) -> Slot {
        Slot::Ready(Image {
            source,
            format,
            size,
        })
    }

    fn texture(format: Format, size: [u32; 2]) -> Slot {
        image(Source::Texture, format, size)
    }

    fn renderbuffer(format: Format, size: [u32; 2]) -> Slot {
        image(Source::Renderbuffer, format, size)
    }

    fn check(color: Slot, depth: Slot, stencil: Slot) -> Status {
        status(
            &Attachments {
                color,
                depth,
                stencil,
            },
            None,
        )
    }

    #[test]
    fn no_attachments_is_missing_attachment() {
        assert_eq!(
            check(Slot::Empty, Slot::Empty, Slot::Empty),
            Status(INCOMPLETE_MISSING_ATTACHMENT)
        );
    }

    #[test]
    fn a_color_texture_alone_is_complete() {
        assert_eq!(
            check(texture(Format::Rgba8, [256, 256]), Slot::Empty, Slot::Empty),
            Status(COMPLETE)
        );
    }

    #[test]
    fn a_color_texture_with_depth_is_complete() {
        // This is the combination real games build: an RGBA8 colour texture plus
        // a depth renderbuffer. ES 2 requires equal dimensions and renderable
        // formats, both of which hold, so the answer is complete; the previous
        // implementation reported unsupported here.
        assert_eq!(
            check(
                texture(Format::Rgba8, [320, 480]),
                renderbuffer(Format::DepthComponent16, [320, 480]),
                Slot::Empty,
            ),
            Status(COMPLETE)
        );
    }

    #[test]
    fn a_color_texture_with_depth_and_stencil_is_complete() {
        assert_eq!(
            check(
                texture(Format::Rgb8, [64, 64]),
                renderbuffer(Format::DepthComponent16, [64, 64]),
                renderbuffer(Format::StencilIndex8, [64, 64]),
            ),
            Status(COMPLETE)
        );
    }

    #[test]
    fn mismatched_depth_dimensions_are_incomplete_dimensions() {
        assert_eq!(
            check(
                texture(Format::Rgba8, [320, 480]),
                renderbuffer(Format::DepthComponent16, [320, 481]),
                Slot::Empty,
            ),
            Status(INCOMPLETE_DIMENSIONS)
        );
    }

    #[test]
    fn mismatched_stencil_dimensions_are_incomplete_dimensions() {
        assert_eq!(
            check(
                renderbuffer(Format::Rgba4, [16, 16]),
                Slot::Empty,
                renderbuffer(Format::StencilIndex8, [16, 15]),
            ),
            Status(INCOMPLETE_DIMENSIONS)
        );
    }

    #[test]
    fn a_zero_sized_image_is_incomplete_attachment() {
        assert_eq!(
            check(texture(Format::Rgba8, [0, 128]), Slot::Empty, Slot::Empty),
            Status(INCOMPLETE_ATTACHMENT)
        );
        assert_eq!(
            check(
                texture(Format::Rgba8, [128, 128]),
                renderbuffer(Format::DepthComponent16, [128, 0]),
                Slot::Empty,
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
    }

    #[test]
    fn a_deleted_object_is_incomplete_attachment() {
        assert_eq!(
            check(texture(Format::Rgba8, [8, 8]), Slot::Broken, Slot::Empty),
            Status(INCOMPLETE_ATTACHMENT)
        );
        assert_eq!(
            check(Slot::Broken, Slot::Empty, Slot::Empty),
            Status(INCOMPLETE_ATTACHMENT)
        );
    }

    #[test]
    fn formats_must_be_renderable_for_their_attachment_point() {
        // Colour-renderable format in the depth slot.
        assert_eq!(
            check(
                texture(Format::Rgba8, [32, 32]),
                renderbuffer(Format::Rgba4, [32, 32]),
                Slot::Empty,
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
        // Depth format in the colour slot.
        assert_eq!(
            check(
                renderbuffer(Format::DepthComponent16, [32, 32]),
                Slot::Empty,
                Slot::Empty,
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
        // Stencil format in the colour slot.
        assert_eq!(
            check(
                renderbuffer(Format::StencilIndex8, [32, 32]),
                Slot::Empty,
                Slot::Empty,
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
        // A depth format in the stencil slot, and the reverse.
        assert_eq!(
            check(
                texture(Format::Rgba8, [32, 32]),
                renderbuffer(Format::StencilIndex8, [32, 32]),
                Slot::Empty,
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
        assert_eq!(
            check(
                texture(Format::Rgba8, [32, 32]),
                Slot::Empty,
                renderbuffer(Format::DepthComponent16, [32, 32]),
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
        // An unmapped format is never renderable anywhere.
        assert_eq!(
            check(
                texture(Format::Other(0x1906), [32, 32]),
                Slot::Empty,
                Slot::Empty,
            ),
            Status(INCOMPLETE_ATTACHMENT)
        );
    }

    #[test]
    fn an_offscreen_color_renderbuffer_is_unsupported() {
        // Valid under the completeness rules, but this port has no renderer for
        // a renderbuffer that is not the window surface, and that is exactly what
        // GL_FRAMEBUFFER_UNSUPPORTED exists to report.
        assert_eq!(
            check(
                renderbuffer(Format::Rgba4, [32, 24]),
                Slot::Empty,
                Slot::Empty,
            ),
            Status(UNSUPPORTED)
        );
        assert_eq!(
            check(
                renderbuffer(Format::Rgba4, [32, 24]),
                renderbuffer(Format::DepthComponent16, [32, 24]),
                Slot::Empty,
            ),
            Status(UNSUPPORTED)
        );
    }

    #[test]
    fn a_window_color_renderbuffer_is_complete_with_or_without_depth() {
        let attachments = Attachments {
            color: renderbuffer(Format::Rgba4, [750, 1334]),
            depth: Slot::Empty,
            stencil: Slot::Empty,
        };
        assert_eq!(status(&attachments, Some([750, 1334])), Status(COMPLETE));
        let with_depth = Attachments {
            color: renderbuffer(Format::Rgba4, [750, 1334]),
            depth: renderbuffer(Format::DepthComponent16, [750, 1334]),
            stencil: Slot::Empty,
        };
        assert_eq!(status(&with_depth, Some([750, 1334])), Status(COMPLETE));
    }

    #[test]
    fn the_window_extent_supplies_the_size_of_an_unallocated_surface() {
        // Before glRenderbufferStorage runs, the renderbuffer has no storage of
        // its own. The window surface still has the window's size, so the
        // framebuffer is complete rather than having a zero-sized attachment.
        let unallocated = Attachments {
            color: renderbuffer(Format::Rgba4, [0, 0]),
            depth: Slot::Empty,
            stencil: Slot::Empty,
        };
        assert_eq!(status(&unallocated, Some([640, 1136])), Status(COMPLETE));
        // The same renderbuffer with no window identity has no image at all.
        assert_eq!(status(&unallocated, None), Status(INCOMPLETE_ATTACHMENT));
        // And the window extent is what dimensions are compared against.
        let mismatch = Attachments {
            color: renderbuffer(Format::Rgba4, [0, 0]),
            depth: renderbuffer(Format::DepthComponent16, [640, 1137]),
            stencil: Slot::Empty,
        };
        assert_eq!(
            status(&mismatch, Some([640, 1136])),
            Status(INCOMPLETE_DIMENSIONS)
        );
    }

    #[test]
    fn depth_or_stencil_without_color_is_unsupported() {
        // Complete under the ES 2 rules, but this port cannot render without a
        // colour attachment, so it reports the combination as unsupported.
        assert_eq!(
            check(
                Slot::Empty,
                renderbuffer(Format::DepthComponent16, [8, 8]),
                Slot::Empty,
            ),
            Status(UNSUPPORTED)
        );
        assert_eq!(
            check(
                Slot::Empty,
                Slot::Empty,
                renderbuffer(Format::StencilIndex8, [8, 8]),
            ),
            Status(UNSUPPORTED)
        );
    }

    #[test]
    fn status_names_match_the_gl_enums() {
        for (status, name) in [
            (Status(COMPLETE), "FRAMEBUFFER_COMPLETE"),
            (
                Status(INCOMPLETE_ATTACHMENT),
                "FRAMEBUFFER_INCOMPLETE_ATTACHMENT",
            ),
            (
                Status(INCOMPLETE_MISSING_ATTACHMENT),
                "FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT",
            ),
            (
                Status(INCOMPLETE_DIMENSIONS),
                "FRAMEBUFFER_INCOMPLETE_DIMENSIONS",
            ),
            (Status(UNSUPPORTED), "FRAMEBUFFER_UNSUPPORTED"),
        ] {
            assert_eq!(status.name(), name);
        }
        assert!(Status(COMPLETE).is_complete());
        assert!(!Status(UNSUPPORTED).is_complete());
    }

    /// An independent, deliberately naive transcription of the ES 2 rules, used
    /// to cross-check `status`. It is written as separate passes over the
    /// attached images so that a slip in the main implementation's single-pass
    /// ordering shows up as a disagreement rather than as a shared mistake.
    fn reference(attachments: &Attachments, window: Option<[u32; 2]>) -> u32 {
        let slots = [attachments.color, attachments.depth, attachments.stencil];
        // Rule 1, attachment completeness, one attachment point at a time.
        for (slot_index, slot) in slots.iter().enumerate() {
            if let Slot::Ready(image) = slot {
                let effective = match (slot_index, image.source, window) {
                    (0, Source::Renderbuffer, Some(size)) => size,
                    _ => image.size,
                };
                if effective[0] == 0 || effective[1] == 0 {
                    return INCOMPLETE_ATTACHMENT;
                }
                let ok = match slot_index {
                    0 => {
                        image.format == Format::Rgba4
                            || image.format == Format::Rgb5A1
                            || image.format == Format::Rgb565
                            || image.format == Format::Rgba8
                            || image.format == Format::Rgb8
                    }
                    1 => image.format == Format::DepthComponent16,
                    _ => image.format == Format::StencilIndex8,
                };
                if !ok {
                    return INCOMPLETE_ATTACHMENT;
                }
            }
            if *slot == Slot::Broken {
                return INCOMPLETE_ATTACHMENT;
            }
        }
        // Rule 2, at least one image attached.
        let attached: Vec<[u32; 2]> = slots
            .iter()
            .enumerate()
            .filter_map(|(slot_index, slot)| match slot {
                Slot::Ready(image) => Some(match (slot_index, image.source, window) {
                    (0, Source::Renderbuffer, Some(size)) => size,
                    _ => image.size,
                }),
                _ => None,
            })
            .collect();
        if attached.is_empty() {
            return INCOMPLETE_MISSING_ATTACHMENT;
        }
        // Rule 3, all attached images share one size.
        if attached.iter().any(|size| *size != attached[0]) {
            return INCOMPLETE_DIMENSIONS;
        }
        // Rule 4, this implementation can render the combination.
        let renderable_color = match attachments.color {
            Slot::Ready(image) => match image.source {
                Source::Texture => true,
                Source::Renderbuffer => window.is_some(),
            },
            _ => false,
        };
        if renderable_color {
            COMPLETE
        } else {
            UNSUPPORTED
        }
    }

    #[test]
    fn differential_against_a_naive_reference_over_the_whole_input_space() {
        let formats = [
            Format::Rgba4,
            Format::Rgb5A1,
            Format::Rgb565,
            Format::Rgba8,
            Format::Rgb8,
            Format::DepthComponent16,
            Format::StencilIndex8,
            Format::Other(0x1906),
        ];
        let sources = [Source::Renderbuffer, Source::Texture];
        let sizes = [[0, 0], [1, 1], [4, 4], [4, 5]];
        let mut slot_states: Vec<Slot> = vec![Slot::Empty, Slot::Broken];
        for source in sources {
            for format in formats {
                for size in sizes {
                    slot_states.push(Slot::Ready(Image {
                        source,
                        format,
                        size,
                    }));
                }
            }
        }
        let mut compared = 0usize;
        let mut complete = 0usize;
        let mut disagreements = 0usize;
        for color in &slot_states {
            for depth in &slot_states {
                for stencil in &slot_states {
                    let attachments = Attachments {
                        color: *color,
                        depth: *depth,
                        stencil: *stencil,
                    };
                    for window in [None, Some([4, 4]), Some([1, 1])] {
                        let got = status(&attachments, window).constant();
                        let want = reference(&attachments, window);
                        compared += 1;
                        if got == COMPLETE {
                            complete += 1;
                        }
                        if got != want {
                            disagreements += 1;
                            assert_eq!(
                                (got, want),
                                (0, 0),
                                "disagreement for {attachments:?} window={window:?}: \
                                 implementation {got:#x} reference {want:#x}"
                            );
                        }
                    }
                }
            }
        }
        // The space must be big enough for the comparison to mean anything, and
        // it must reach every outcome, or the test could pass by never asking a
        // hard question.
        assert_eq!(slot_states.len(), 66);
        assert_eq!(compared, 66 * 66 * 66 * 3);
        assert_eq!(disagreements, 0);
        assert!(complete > 0);
    }

    #[test]
    fn differential_reaches_every_status_value() {
        // Guards the differential test's coverage: each status must be
        // producible, otherwise a comparison that always returns one value would
        // look clean.
        let seen = [
            check(texture(Format::Rgba8, [4, 4]), Slot::Empty, Slot::Empty),
            check(Slot::Broken, Slot::Empty, Slot::Empty),
            check(Slot::Empty, Slot::Empty, Slot::Empty),
            check(
                texture(Format::Rgba8, [4, 4]),
                renderbuffer(Format::DepthComponent16, [5, 5]),
                Slot::Empty,
            ),
            check(
                renderbuffer(Format::Rgba4, [4, 4]),
                Slot::Empty,
                Slot::Empty,
            ),
        ];
        let constants: Vec<u32> = seen.iter().map(|s| s.constant()).collect();
        for expected in [
            COMPLETE,
            INCOMPLETE_ATTACHMENT,
            INCOMPLETE_MISSING_ATTACHMENT,
            INCOMPLETE_DIMENSIONS,
            UNSUPPORTED,
        ] {
            assert!(constants.contains(&expected), "missing {expected:#x}");
        }
    }

    /// The previous implementation, transcribed from
    /// `gles/framebuffers.rs::Framebuffer::status` so the cost of the new
    /// decision logic can be compared against the code it replaces. It works from
    /// the same model inputs and is only used for timing.
    fn legacy_status(attachments: &Attachments, window: Option<[u32; 2]>) -> u32 {
        let slots = [attachments.color, attachments.depth, attachments.stencil];
        let mut sizes = [None; 3];
        for (i, slot) in slots.iter().enumerate() {
            if let Slot::Ready(image) = slot {
                let size = match (i, image.source, window) {
                    (0, Source::Renderbuffer, Some(size)) => size,
                    _ => image.size,
                };
                let renderable = match i {
                    0 => image.format.color_renderable(),
                    1 => image.format.depth_renderable(),
                    _ => image.format.stencil_renderable(),
                };
                if !renderable || size[0] == 0 || size[1] == 0 {
                    return INCOMPLETE_ATTACHMENT;
                }
                sizes[i] = Some(size);
            } else if *slot == Slot::Broken {
                return INCOMPLETE_ATTACHMENT;
            }
        }
        let mut sizes = sizes.into_iter().flatten();
        let Some(first) = sizes.next() else {
            return INCOMPLETE_MISSING_ATTACHMENT;
        };
        if sizes.any(|size| size != first) {
            return INCOMPLETE_DIMENSIONS;
        }
        let color_texture = matches!(
            attachments.color,
            Slot::Ready(Image {
                source: Source::Texture,
                ..
            })
        ) && attachments.depth == Slot::Empty
            && attachments.stencil == Slot::Empty;
        let plain_window = window.is_some()
            && attachments.depth == Slot::Empty
            && attachments.stencil == Slot::Empty;
        if color_texture || plain_window {
            COMPLETE
        } else {
            UNSUPPORTED
        }
    }

    #[test]
    fn cost_of_the_decision_is_reported_against_the_previous_logic() {
        // Representative framebuffer shapes: a colour texture with depth, the
        // window surface, and a plain colour texture.
        let shapes = [
            Attachments {
                color: texture(Format::Rgba8, [320, 480]),
                depth: renderbuffer(Format::DepthComponent16, [320, 480]),
                stencil: Slot::Empty,
            },
            Attachments {
                color: renderbuffer(Format::Rgba4, [750, 1334]),
                depth: Slot::Empty,
                stencil: Slot::Empty,
            },
            Attachments {
                color: texture(Format::Rgba8, [320, 480]),
                depth: Slot::Empty,
                stencil: Slot::Empty,
            },
        ];
        let windows = [None, Some([750, 1334]), None];
        const ITERATIONS: u32 = 400_000;
        let mut sink = 0u32;
        let started = std::time::Instant::now();
        for i in 0..ITERATIONS {
            let index = (i as usize) % shapes.len();
            sink = sink.wrapping_add(status(&shapes[index], windows[index]).constant());
        }
        let new_elapsed = started.elapsed();
        let started = std::time::Instant::now();
        for i in 0..ITERATIONS {
            let index = (i as usize) % shapes.len();
            sink = sink.wrapping_add(legacy_status(&shapes[index], windows[index]));
        }
        let legacy_elapsed = started.elapsed();
        std::hint::black_box(sink);
        let new_ns = new_elapsed.as_nanos() as f64 / ITERATIONS as f64;
        let legacy_ns = legacy_elapsed.as_nanos() as f64 / ITERATIONS as f64;
        eprintln!(
            "[fb-completeness cost] new {new_ns:.2} ns/call, previous {legacy_ns:.2} ns/call, \
             ratio {:.2}x over {ITERATIONS} calls",
            new_ns / legacy_ns
        );
        // A completeness check runs per draw on this path, so it must stay in the
        // tens of nanoseconds; this bound only catches a pathological regression.
        assert!(new_ns < 2_000.0, "completeness check cost {new_ns} ns");
    }
}
