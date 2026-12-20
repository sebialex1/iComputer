//! Instance-variable layout, which is what `ivar_getOffset` reports.
//!
//! The runtime semantics this encodes come from Apple's own documentation:
//!
//! * `ivar_getOffset` "returns the offset of an instance variable" — the byte
//!   offset from the start of the instance, which is what a caller adds to an
//!   object pointer to reach the field. For `id` or other object-typed variables
//!   the documentation says to use `object_getIvar`/`object_setIvar` instead of
//!   using this offset to access the data directly, so nothing here assumes
//!   object ivars can be read raw.
//! * `class_addIvar(cls, name, size, alignment, types)` takes an alignment byte
//!   whose meaning is "the instance variable's minimum alignment in bytes is
//!   `1 << align`", and for pointer types the caller passes
//!   `log2(sizeof(pointer_type))`. The parameter here is that same `align` byte,
//!   not a byte count, so a class definition transcribed from guest metadata maps
//!   straight onto it.
//! * 64-bit Objective-C ivars are non-fragile, and the documented way to get an
//!   ivar's offset is `ivar_getOffset(class_getInstanceVariable(...))` rather than
//!   `offsetof`. That means the offset is a property of the realised class: it is
//!   assigned when the ivar is added and never recomputed from a compile-time
//!   layout.
//!
//! So the model is: a class starts at the instance size of its superclass (the
//! root class's size already covers the `isa` word), each added ivar is placed at
//! the next multiple of its alignment, and the offset recorded at that moment is
//! exactly what `ivar_getOffset` returns for the rest of the process's life.
//!
//! There are two instance sizes in objc4 and they are not interchangeable, so both
//! are modelled here:
//!
//! * The unaligned one (`class_ro_t::instanceSize`, `unalignedInstanceSize()`) is
//!   where the last ivar ended. `class_addIvar` places the next ivar from it —
//!   objc4 computes `uint32_t offset = cls->unalignedInstanceSize();` then rounds
//!   that offset up to `1 << alignment` — and a subclass's `instanceStart` is set
//!   from `superclass->unalignedInstanceSize()`. [`IvarLayout::unaligned_instance_size`]
//!   is this number, and it is what [`IvarLayout::new`] expects of a superclass.
//! * The aligned one is what `class_getInstanceSize` returns: objc4's
//!   `class_getInstanceSize` returns `cls->alignedInstanceSize()`, which is
//!   `word_align(unalignedInstanceSize())`, and `word_align` masks with
//!   `WORD_MASK = 7` on LP64. [`IvarLayout::instance_size`] is that number, and it
//!   is what a caller allocating an instance should use.
//!
//! What this is not: a runtime that can answer for a guest `Ivar` handle, because
//! `wineglass-objc` has no ivar model at all — `ClassInfo` holds methods and no
//! instance variables, and there is no `class_addIvar`. That gap is recorded in
//! the task log rather than hidden behind a function that returns a constant.

/// The word alignment objc4 rounds instance sizes to on 64-bit platforms:
/// `objc-os.h` defines `WORD_SHIFT 3` and `WORD_MASK 7` under `__LP64__`, and
/// `word_align(x)` is `(x + WORD_MASK) & ~WORD_MASK`.
pub const WORD_ALIGNMENT: usize = 8;

/// One realised instance variable: where it sits and how big it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ivar {
    /// Byte offset from the start of an instance: the value `ivar_getOffset`
    /// returns.
    pub offset: usize,
    /// The ivar's size in bytes, as passed to `class_addIvar`.
    pub size: usize,
    /// The alignment byte as passed to `class_addIvar`, i.e. `1 << align` is the
    /// alignment in bytes.
    pub alignment: u8,
}

impl Ivar {
    /// The alignment in bytes, `1 << alignment`.
    pub fn alignment_bytes(&self) -> usize {
        1usize << self.alignment
    }
}

/// The layout of one class's instance variables, built the way the runtime builds
/// it: start from the superclass's instance size, then add ivars one at a time.
#[derive(Debug, Clone)]
pub struct IvarLayout {
    ivars: Vec<Ivar>,
    next: usize,
}

impl IvarLayout {
    /// Start a class whose superclass's instances are
    /// `superclass_unaligned_instance_size` bytes — objc4 sets a subclass's
    /// `instanceStart` from `superclass->unalignedInstanceSize()`. For a root class
    /// that size already includes the `isa` word.
    pub fn new(superclass_unaligned_instance_size: usize) -> Self {
        Self {
            ivars: Vec::new(),
            next: superclass_unaligned_instance_size,
        }
    }

    /// Add an ivar with `class_addIvar`'s arguments and return the offset the
    /// runtime would record. The offset is the next multiple of `1 << alignment`
    /// at or after the current instance size, which is what both keeps the field
    /// aligned and lays the ivars out in declaration order.
    pub fn add_ivar(&mut self, size: usize, alignment: u8) -> usize {
        let align = 1usize << alignment;
        let offset = self.next.next_multiple_of(align);
        self.ivars.push(Ivar {
            offset,
            size,
            alignment,
        });
        self.next = offset + size;
        offset
    }

    /// `ivar_getOffset` for the ivar at `index`: the offset recorded when it was
    /// added. The returned value never changes afterwards.
    pub fn ivar_offset(&self, index: usize) -> Option<usize> {
        self.ivars.get(index).map(|ivar| ivar.offset)
    }

    /// The ivar itself, for callers that need its size or alignment as well.
    pub fn ivar(&self, index: usize) -> Option<&Ivar> {
        self.ivars.get(index)
    }

    /// The number of ivars added so far.
    pub fn len(&self) -> usize {
        self.ivars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ivars.is_empty()
    }

    /// `unalignedInstanceSize()`: where the last ivar ended, without the word
    /// rounding. This is the number `class_addIvar` places the next ivar from and
    /// the number a subclass's `instanceStart` is set from.
    pub fn unaligned_instance_size(&self) -> usize {
        self.next
    }

    /// `class_getInstanceSize`: "the size in bytes of instances of a class", which
    /// objc4 returns as `alignedInstanceSize()`, i.e. the unaligned size rounded up
    /// to the word alignment.
    pub fn instance_size(&self) -> usize {
        self.next.next_multiple_of(WORD_ALIGNMENT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root class on 64-bit arm: the `isa` word occupies the first 8 bytes.
    fn root() -> IvarLayout {
        IvarLayout::new(8)
    }

    #[test]
    fn the_first_ivar_starts_after_the_isa_word() {
        let mut layout = root();
        // An int, alignment byte 2 (1 << 2 = 4 bytes).
        let offset = layout.add_ivar(4, 2);
        assert_eq!(offset, 8);
        assert_eq!(layout.ivar_offset(0), Some(8));
        // The last ivar ends at 12, and class_getInstanceSize rounds that to a word.
        assert_eq!(layout.unaligned_instance_size(), 12);
        assert_eq!(layout.instance_size(), 16);
    }

    #[test]
    fn ivars_are_aligned_to_their_own_alignment() {
        let mut layout = root();
        // char (1 byte, align 0), int (4, align 2), double (8, align 3).
        let c = layout.add_ivar(1, 0);
        let i = layout.add_ivar(4, 2);
        let d = layout.add_ivar(8, 3);
        assert_eq!((c, i, d), (8, 12, 16));
        for index in 0..layout.len() {
            let ivar = layout.ivar(index).expect("ivar");
            assert_eq!(
                ivar.offset % ivar.alignment_bytes(),
                0,
                "ivar {index} is misaligned"
            );
        }
        // The struct ends right after the double.
        assert_eq!(layout.instance_size(), 24);
    }

    #[test]
    fn padding_is_inserted_when_the_next_field_needs_it() {
        let mut layout = root();
        // A char at 8 makes the next free byte 9; a double must land on 16.
        assert_eq!(layout.add_ivar(1, 0), 8);
        assert_eq!(layout.add_ivar(8, 3), 16);
        assert_eq!(layout.unaligned_instance_size(), 24);
        assert_eq!(layout.instance_size(), 24);
        // And an int after the char but before the double would sit at 12.
        let mut packed = root();
        packed.add_ivar(1, 0);
        assert_eq!(packed.add_ivar(4, 2), 12);
        assert_eq!(packed.add_ivar(8, 3), 16);
    }

    #[test]
    fn a_subclass_starts_at_the_superclass_instance_size() {
        let mut base = root();
        base.add_ivar(4, 2);
        base.add_ivar(8, 3);
        assert_eq!(base.unaligned_instance_size(), 24);
        assert_eq!(base.instance_size(), 24);
        // The subclass's first ivar is laid out after everything the superclass
        // declared, which is what non-fragile ivars mean for a guest that adds
        // ivars after the class already exists.
        let mut derived = IvarLayout::new(base.unaligned_instance_size());
        assert_eq!(derived.add_ivar(8, 3), 24);
        assert_eq!(derived.unaligned_instance_size(), 32);
        // The superclass's offsets are untouched by the subclass.
        assert_eq!(base.ivar_offset(0), Some(8));
        assert_eq!(base.ivar_offset(1), Some(16));
    }

    #[test]
    fn the_recorded_offset_is_stable_after_more_ivars_are_added() {
        let mut layout = root();
        let first = layout.add_ivar(4, 2);
        let recorded = layout.ivar_offset(0);
        layout.add_ivar(8, 3);
        layout.add_ivar(2, 1);
        assert_eq!(recorded, Some(first));
        assert_eq!(layout.ivar_offset(0), recorded);
        // An index that was never added has no offset.
        assert_eq!(layout.ivar_offset(3), None);
    }

    #[test]
    fn the_offset_reaches_the_field_in_a_real_instance_buffer() {
        // The guest-visible effect: a pointer plus the returned offset addresses
        // the ivar and nothing else. Build a class with an int and a double and
        // write through the offsets into a byte buffer sized like the instance.
        let mut layout = root();
        let int_offset = layout.add_ivar(4, 2);
        let double_offset = layout.add_ivar(8, 3);
        let mut instance = vec![0u8; layout.unaligned_instance_size()];

        instance[int_offset..int_offset + 4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        instance[double_offset..double_offset + 8].copy_from_slice(&1.5f64.to_le_bytes());

        assert_eq!(
            u32::from_le_bytes(instance[8..12].try_into().expect("int")),
            0x1234_5678
        );
        assert_eq!(
            f64::from_le_bytes(instance[16..24].try_into().expect("double")),
            1.5
        );
        // The four padding bytes between the int and the double stay zero, so the
        // two fields do not overlap.
        assert_eq!(&instance[12..16], &[0, 0, 0, 0]);
        assert_eq!(layout.unaligned_instance_size(), instance.len());
        // Allocating the instance would round that up: class_getInstanceSize is
        // 24 here because 24 is already a multiple of the word.
        assert_eq!(layout.instance_size(), 24);
    }

    #[test]
    fn a_pointer_ivar_uses_log2_of_the_pointer_size() {
        // The documentation's rule for pointer-typed ivars: pass
        // log2(sizeof(pointer_type)), which is 3 for an 8-byte pointer.
        let mut layout = root();
        let offset = layout.add_ivar(8, 3);
        assert_eq!(offset, 8);
        assert_eq!(layout.ivar(0).expect("ivar").alignment_bytes(), 8);
    }

    #[test]
    fn class_get_instance_size_rounds_up_to_a_word() {
        // objc4's class_getInstanceSize returns alignedInstanceSize(), which is
        // word_align(unalignedInstanceSize()) with WORD_MASK 7 on LP64.
        let cases: [(usize, usize); 4] = [
            // (bytes the ivars occupy, class_getInstanceSize)
            (9, 16),
            (12, 16),
            (24, 24),
            (25, 32),
        ];
        for (occupied, expected) in cases {
            let mut layout = root();
            // A char makes the end odd, which is the case rounding exists for.
            let mut filled = 8;
            layout.add_ivar(1, 0);
            filled += 1;
            // Then one opaque ivar that covers the rest of the requested span.
            if occupied > filled {
                layout.add_ivar(occupied - filled, 0);
            }
            assert_eq!(layout.unaligned_instance_size(), occupied);
            assert_eq!(layout.instance_size(), expected, "occupied {occupied}");
        }
    }

    #[test]
    fn placement_uses_the_unaligned_end_not_the_aligned_size() {
        // The discriminating case: a char ends the ivars at 9, class_getInstanceSize
        // is 16, and the next int must still go at 12 rather than after the rounding.
        let mut layout = root();
        assert_eq!(layout.add_ivar(1, 0), 8);
        assert_eq!(layout.unaligned_instance_size(), 9);
        assert_eq!(layout.instance_size(), 16);
        assert_eq!(layout.add_ivar(4, 2), 12);
        assert_eq!(layout.add_ivar(1, 0), 16);
        assert_eq!(layout.unaligned_instance_size(), 17);
        assert_eq!(layout.instance_size(), 24);
    }

    #[test]
    fn a_subclass_starts_at_the_superclass_unaligned_size() {
        // objc4 sets the subclass's instanceStart from
        // superclass->unalignedInstanceSize(), so an odd superclass end is rounded
        // up by the subclass's own first ivar alignment, not by the superclass.
        let mut base = root();
        base.add_ivar(1, 0);
        assert_eq!(base.unaligned_instance_size(), 9);
        let mut derived = IvarLayout::new(base.unaligned_instance_size());
        assert_eq!(derived.add_ivar(8, 3), 16);
        assert_eq!(derived.unaligned_instance_size(), 24);
        // A one-byte first ivar in the subclass sits at 9, right after the
        // superclass's last byte.
        let mut byte_derived = IvarLayout::new(base.unaligned_instance_size());
        assert_eq!(byte_derived.add_ivar(1, 0), 9);
    }
}
