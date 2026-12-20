//! Instanced `glDrawArrays`: the documented expansion and its validation.
//!
//! `glDrawArraysInstanced(mode, first, count, instancecount)` behaves
//! identically to `glDrawArrays` except that `instancecount` instances of the
//! element range are executed and the instance counter advances for each
//! iteration. Attributes whose divisor is non-zero advance once every divisor
//! instances instead of once per vertex.
//!
//! The runtime had no instancing at all: only `glDrawArrays` and
//! `glDrawElements` are registered, no vertex attribute carries a divisor, and
//! the entry point is absent, so a guest that instances geometry draws nothing
//! and gets no error. This module is the part of the fix that can be decided
//! without a renderer: the documented validation, the documented iteration
//! order, and the documented element index for instanced attributes. Fetching
//! and drawing stay in `gles/draw.rs`, which this task does not own — the
//! integration is requested in `docs/android-port-handoff/agents/T189.md`.
//!
//! The module depends on nothing from the crate, so its tests run standalone
//! until the module is registered.

/// Largest element range accepted for one draw, matching the existing
/// non-instanced path's input bound.
pub(super) const MAX_INPUT: usize = 65_536;

/// Largest vertex count retained for one frame, matching the existing
/// non-instanced path's budget. Instancing multiplies the element range by the
/// instance count, so this is the limit that instanced draws actually hit.
pub(super) const MAX_FRAME_VERTICES: usize = 1 << 20;

/// GL error codes this module can report.
pub(super) const INVALID_ENUM: u32 = 0x500;
pub(super) const INVALID_VALUE: u32 = 0x501;
pub(super) const OUT_OF_MEMORY: u32 = 0x505;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Error {
    /// `mode` is not a primitive this renderer accepts.
    InvalidEnum,
    /// A negative `first`, `count` or `instancecount`.
    InvalidValue,
    /// The expanded vertex count would exceed the frame budget.
    OutOfMemory,
}

impl Error {
    pub(super) fn code(self) -> u32 {
        match self {
            Self::InvalidEnum => INVALID_ENUM,
            Self::InvalidValue => INVALID_VALUE,
            Self::OutOfMemory => OUT_OF_MEMORY,
        }
    }
}

/// Accepts the primitive modes the existing non-instanced path renders.
///
/// The renderer handles modes `0x0001..=0x0006` (lines through triangle fan)
/// and declines `GL_POINTS`; an instanced draw must not silently accept a mode
/// its non-instanced equivalent would decline, so the same set is used here.
fn mode_supported(mode: u32) -> bool {
    matches!(mode, 0x0001..=0x0006)
}

/// Validate a `glDrawArraysInstanced` call, in a fixed order: `mode`, then
/// `first`, then `count`, then `instancecount`.
///
/// The order is this module's choice (the specification only says an
/// appropriate error is generated); it is fixed so a guest sees a stable error
/// and the unit test can assert which one wins when several arguments are
/// invalid.
pub(super) fn validate(
    mode: u32,
    first: i32,
    count: i32,
    instancecount: i32,
) -> Result<(), Error> {
    if !mode_supported(mode) {
        return Err(Error::InvalidEnum);
    }
    // Negative values are invalid for all three integer arguments.
    if first < 0 || count < 0 || instancecount < 0 {
        return Err(Error::InvalidValue);
    }
    Ok(())
}

/// Number of vertices an instanced draw expands to: `count * instancecount`.
///
/// Returns `Err(OutOfMemory)` when the range or the product exceeds the frame
/// budget, so the caller declines the draw instead of allocating past it.
pub(super) fn total_vertices(count: i32, instancecount: i32) -> Result<usize, Error> {
    if count < 0 || instancecount < 0 {
        return Err(Error::InvalidValue);
    }
    let count = count as usize;
    if count > MAX_INPUT {
        return Err(Error::OutOfMemory);
    }
    let total = count
        .checked_mul(instancecount as usize)
        .ok_or(Error::OutOfMemory)?;
    if total > MAX_FRAME_VERTICES {
        return Err(Error::OutOfMemory);
    }
    Ok(total)
}

/// Element index for a non-instanced attribute (divisor 0) at `vertex` within
/// the element range starting at `first`: the same index `glDrawArrays` uses.
pub(super) fn element_index(first: i32, vertex: usize) -> u64 {
    first.max(0) as u64 + vertex as u64
}

/// Element index for an instanced attribute with a non-zero divisor.
///
/// An instanced attribute advances once every `divisor` instances, so the
/// element fetched is `instance / divisor`; the draw's `first` offset does not
/// apply to it. `divisor` of zero means the attribute advances once per vertex,
/// which is [`element_index`]'s job, so this returns `None` rather than
/// inventing an index.
pub(super) fn instanced_attribute_index(instance: u32, divisor: u32) -> Option<u32> {
    if divisor == 0 {
        return None;
    }
    Some(instance / divisor)
}

/// Walk the vertices an instanced draw produces, in the documented order:
/// instances outer, elements inner, so the element range repeats once per
/// instance and the instance counter advances between repetitions.
///
/// The callback receives the instance index and the element index for
/// non-instanced attributes. Instanced attributes are read with
/// [`instanced_attribute_index`] from the same instance value.
pub(super) fn for_each_vertex<F>(
    mode: u32,
    first: i32,
    count: i32,
    instancecount: i32,
    mut each: F,
) -> Result<usize, Error>
where
    F: FnMut(u32, u64),
{
    validate(mode, first, count, instancecount)?;
    let total = total_vertices(count, instancecount)?;
    for instance in 0..instancecount as u32 {
        for vertex in 0..count as usize {
            each(instance, element_index(first, vertex));
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIANGLES: u32 = 0x0004;

    #[test]
    fn validation_reports_documented_errors_in_a_fixed_order() {
        assert_eq!(validate(TRIANGLES, 0, 3, 2), Ok(()));
        // Mode is checked first: GL_POINTS (0) and values past triangle fan are
        // not in the set the non-instanced path renders.
        assert_eq!(validate(0x0000, 0, 3, 2), Err(Error::InvalidEnum));
        assert_eq!(validate(0x0007, 0, 3, 2), Err(Error::InvalidEnum));
        // Mode wins over an invalid count, so the order is deterministic.
        assert_eq!(validate(0x0000, 0, -1, 2), Err(Error::InvalidEnum));
        // Negative first/count/instancecount are invalid values.
        assert_eq!(validate(TRIANGLES, -1, 3, 2), Err(Error::InvalidValue));
        assert_eq!(validate(TRIANGLES, 0, -1, 2), Err(Error::InvalidValue));
        assert_eq!(validate(TRIANGLES, 0, 3, -1), Err(Error::InvalidValue));
        // Error codes are the GL values the renderer already raises.
        assert_eq!(Error::InvalidEnum.code(), 0x0500);
        assert_eq!(Error::InvalidValue.code(), 0x0501);
        assert_eq!(Error::OutOfMemory.code(), 0x0505);
    }

    #[test]
    fn instances_are_outer_and_elements_inner() {
        let mut seen = Vec::new();
        let total = for_each_vertex(TRIANGLES, 5, 3, 2, |instance, element| {
            seen.push((instance, element));
        })
        .unwrap();
        assert_eq!(total, 6);
        assert_eq!(
            seen,
            vec![(0, 5), (0, 6), (0, 7), (1, 5), (1, 6), (1, 7)]
        );
    }

    #[test]
    fn zero_instances_draws_nothing_without_error() {
        let mut calls = 0;
        let total = for_each_vertex(TRIANGLES, 0, 3, 0, |_, _| calls += 1).unwrap();
        assert_eq!(total, 0);
        assert_eq!(calls, 0);
        // Zero count is likewise an empty, error-free draw.
        let total = for_each_vertex(TRIANGLES, 0, 0, 4, |_, _| calls += 1).unwrap();
        assert_eq!(total, 0);
        assert_eq!(calls, 0);
    }

    #[test]
    fn expanded_vertex_count_is_bounded_by_the_frame_budget() {
        assert_eq!(total_vertices(3, 2), Ok(6));
        assert_eq!(total_vertices(0, 1000), Ok(0));
        assert_eq!(total_vertices(1000, 0), Ok(0));
        // Exactly at the budget is accepted, one past it is not.
        assert_eq!(total_vertices(MAX_INPUT as i32, 16), Ok(MAX_FRAME_VERTICES));
        assert_eq!(
            total_vertices(MAX_INPUT as i32, 17),
            Err(Error::OutOfMemory)
        );
        // An element range larger than the input bound is declined before the
        // product is even considered.
        assert_eq!(
            total_vertices(MAX_INPUT as i32 + 1, 1),
            Err(Error::OutOfMemory)
        );
        assert_eq!(total_vertices(-1, 1), Err(Error::InvalidValue));
    }

    #[test]
    fn oversized_draw_is_declined_before_any_vertex_is_emitted() {
        let mut calls = 0;
        let result = for_each_vertex(TRIANGLES, 0, MAX_INPUT as i32, 17, |_, _| calls += 1);
        assert_eq!(result, Err(Error::OutOfMemory));
        assert_eq!(calls, 0);
    }

    #[test]
    fn instanced_attribute_index_follows_the_divisor() {
        // Divisor 1: one element per instance.
        let one: Vec<_> = (0..4)
            .map(|i| instanced_attribute_index(i, 1).unwrap())
            .collect();
        assert_eq!(one, vec![0, 1, 2, 3]);
        // Divisor 2: each element covers two instances.
        let two: Vec<_> = (0..6)
            .map(|i| instanced_attribute_index(i, 2).unwrap())
            .collect();
        assert_eq!(two, vec![0, 0, 1, 1, 2, 2]);
        // Divisor 3: triples.
        let three: Vec<_> = (0..7)
            .map(|i| instanced_attribute_index(i, 3).unwrap())
            .collect();
        assert_eq!(three, vec![0, 0, 0, 1, 1, 1, 2]);
        // Divisor 0 is per-vertex data, not instanced data: refused rather
        // than given a fabricated index.
        assert_eq!(instanced_attribute_index(5, 0), None);
    }

    #[test]
    fn first_offsets_non_instanced_attributes_only() {
        // The element range starts at `first`...
        assert_eq!(element_index(7, 0), 7);
        assert_eq!(element_index(7, 2), 9);
        assert_eq!(element_index(0, 0), 0);
        // ...while an instanced attribute advances per instance from zero, so
        // the same instance reads the same element whatever `first` is. This is
        // asserted by construction: instanced_attribute_index takes no `first`.
        assert_eq!(instanced_attribute_index(3, 1), Some(3));
        assert_eq!(instanced_attribute_index(3, 4), Some(0));
    }
}
