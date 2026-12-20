//! `XPACI` / `XPACD` / `XPACLRI`: the pointer-authentication strip variants.
//!
//! What the architecture says these do: they remove the pointer authentication
//! code from a pointer without authenticating it, restoring the original address.
//! The invariant that matters here is that bit 55 decides which half of the
//! address space the pointer is in, and the stripped pointer is the same address
//! with the PAC field replaced by the sign extension of that bit — the upper half
//! gets ones, the lower half gets zeros. `XPACLRI` is the hint-space encoding of
//! the same operation applied to `X30`, usable even where `FEAT_PAuth` is absent.
//!
//! What this runtime does with pointer authentication: nothing is ever signed.
//! [`crate::cpu::exec_system`] treats the whole `PAC*`/`AUT*` group as the
//! identity, so a pointer in a register never carries a PAC field, and stripping
//! it therefore changes nothing. [`PointerAuthentication::unsigned`] is the
//! configuration that matches that state: a zero PAC mask, so `XPAC*` is the
//! identity for every pointer the guest can produce, which is also what makes the
//! signed-pointer round trip (`PACIA` then `XPACI`) return the original pointer.
//!
//! The stripping arithmetic is still implemented rather than skipped, with the
//! mask as an explicit parameter, so the behaviour is the architectural one: a
//! context that did sign pointers would need only a non-zero mask, and the tests
//! use hand-computed vectors with a non-zero mask to show the function is not a
//! no-op by construction.
//!
//! Not modelled, and deliberately: `PACGA`, which writes a keyed 32-bit code
//! rather than transforming a pointer, and the authentication instructions
//! themselves. Both need the key registers, which this runtime does not hold.

/// The XPAC-family instruction a 32-bit A64 word encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Xpac {
    /// Strip the PAC from an instruction address in `Xd`.
    Xpaci,
    /// Strip the PAC from a data address in `Xd`.
    Xpacd,
    /// Strip the PAC from the link register, encoded in hint space.
    Xpaclri,
}

/// `XPACI Xd` / `XPACD Xd`: data-processing, one source, opcode2 `00001`, with
/// `Rn` fixed at 31 and bit 10 selecting instruction (0) or data (1). The mask
/// keeps every bit above the `Rd` field, so `Rn` must be 31, bit 10 still
/// distinguishes the two variants, and a `PACIA`-shaped word cannot match.
const XPAC_MASK: u32 = 0xffff_ffe0;
const XPACI_VALUE: u32 = 0xdac1_43e0;
const XPACD_VALUE: u32 = 0xdac1_47e0;

/// `XPACLRI`, encoded as `HINT #7`.
const XPACLRI_WORD: u32 = 0xd503_20ff;

/// The register `XPACLRI` operates on: the link register.
pub const XPACLRI_REGISTER: u32 = 30;

impl Xpac {
    /// Decode the XPAC family, or `None` for any other word.
    pub fn classify(word: u32) -> Option<Self> {
        if word == XPACLRI_WORD {
            return Some(Self::Xpaclri);
        }
        if word & XPAC_MASK == XPACI_VALUE {
            return Some(Self::Xpaci);
        }
        if word & XPAC_MASK == XPACD_VALUE {
            return Some(Self::Xpacd);
        }
        None
    }

    /// The register the instruction strips: `Xd` for the register forms, `X30`
    /// for `XPACLRI`, which has no register field.
    pub fn target_register(self, word: u32) -> u32 {
        match self {
            Self::Xpaci | Self::Xpacd => word & 31,
            Self::Xpaclri => XPACLRI_REGISTER,
        }
    }

    /// True for the hint-space variant, which is available even without
    /// `FEAT_PAuth`.
    pub fn is_hint_space(self) -> bool {
        matches!(self, Self::Xpaclri)
    }
}

/// Whether bit 55 selects the upper half of the address space. PAC insertion
/// never modifies this bit, so it is the one bit a strip must preserve.
pub const REGION_BIT: u32 = 55;

/// Pointer-authentication configuration as far as stripping is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerAuthentication {
    /// Bits that can hold a PAC, and that a strip replaces with the sign
    /// extension of bit 55. Zero when no pointer is ever signed.
    pac_mask: u64,
}

impl PointerAuthentication {
    /// The configuration this runtime actually runs with: no pointer is signed,
    /// so no bits hold a PAC and stripping is the identity. This matches
    /// `exec_system`'s treatment of the `PAC*`/`AUT*` group as the identity.
    pub const fn unsigned() -> Self {
        Self { pac_mask: 0 }
    }

    /// A configuration whose PAC field occupies `pac_mask` bits. The mask must
    /// not include bit 55, which the architecture never lets a PAC change.
    pub const fn with_pac_mask(pac_mask: u64) -> Self {
        Self { pac_mask }
    }

    pub const fn pac_mask(&self) -> u64 {
        self.pac_mask
    }

    /// The original pointer: the PAC field replaced by copies of bit 55. Upper
    /// half pointers get ones, lower half pointers get zeros, which is what
    /// leaves a canonical address behind.
    pub fn strip(&self, pointer: u64) -> u64 {
        let upper_half = pointer & (1u64 << REGION_BIT) != 0;
        if upper_half {
            pointer | self.pac_mask
        } else {
            pointer & !self.pac_mask
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_variants_decode_from_their_encodings() {
        // XPACI/XPACD differ only in bit 10; rd is in bits 4:0.
        assert_eq!(Xpac::classify(0xdac1_43e0), Some(Xpac::Xpaci));
        assert_eq!(Xpac::classify(0xdac1_47e0), Some(Xpac::Xpacd));
        assert_eq!(Xpac::classify(0xdac1_43fe), Some(Xpac::Xpaci));
        assert_eq!(Xpac::classify(0xdac1_43f9), Some(Xpac::Xpaci));
        assert_eq!(Xpac::classify(0xdac1_47ff), Some(Xpac::Xpacd));
        // XPACLRI is hint #7.
        assert_eq!(Xpac::classify(0xd503_20ff), Some(Xpac::Xpaclri));
        // The neighbours in the same space are not XPAC.
        assert_eq!(Xpac::classify(0xd503_201f), None); // NOP
        assert_eq!(Xpac::classify(0xdac1_0000), None); // PACIA-shaped, Rn not 31
        assert_eq!(Xpac::classify(0xdac1_23e0), None); // PACIB-shaped
        assert_eq!(Xpac::classify(0x9ac0_3000), None); // PACGA, not a pointer transform
    }

    #[test]
    fn the_target_register_comes_from_the_instruction() {
        // xpaci x17
        let word = 0xdac1_43f1;
        let kind = Xpac::classify(word).expect("xpaci");
        assert_eq!(kind, Xpac::Xpaci);
        assert_eq!(kind.target_register(word), 17);
        // xpacd x30
        let word = 0xdac1_47fe;
        let kind = Xpac::classify(word).expect("xpacd");
        assert_eq!(kind, Xpac::Xpacd);
        assert_eq!(kind.target_register(word), 30);
        // XPACLRI targets the link register, whatever else the word holds.
        let kind = Xpac::classify(0xd503_20ff).expect("xpaclri");
        assert_eq!(kind.target_register(0xd503_20ff), 30);
        assert!(kind.is_hint_space());
        assert!(!Xpac::Xpaci.is_hint_space());
    }

    #[test]
    fn stripping_is_the_identity_when_no_pointer_is_signed() {
        let pauth = PointerAuthentication::unsigned();
        assert_eq!(pauth.pac_mask(), 0);
        // A typical text pointer, a tagged pointer, and an upper-half pointer.
        for pointer in [
            0x0000_0001_0000_3f40u64,
            0x0000_0001_8000_1000,
            0x0000_00ff_ffff_0000,
            0x0080_0000_0000_0000,
            0xffff_ffff_0000_1234,
            0xffff_ff80_0000_0000,
        ] {
            assert_eq!(
                pauth.strip(pointer),
                pointer,
                "{pointer:#x} must not change"
            );
        }
    }

    #[test]
    fn a_nonzero_pac_mask_clears_the_lower_half_field() {
        // PAC field in bits 55:48. A lower-half pointer (bit 55 clear) with the
        // field set to 0x12 becomes the plain address.
        let pauth = PointerAuthentication::with_pac_mask(0x00ff_0000_0000_0000);
        let signed = 0x0012_0000_0000_1000u64;
        assert_eq!(signed & (1 << REGION_BIT), 0);
        assert_eq!(pauth.strip(signed), 0x0000_0000_0000_1000);
        // Stripping twice changes nothing more: the field is already gone.
        assert_eq!(pauth.strip(pauth.strip(signed)), 0x0000_0000_0000_1000);
    }

    #[test]
    fn a_nonzero_pac_mask_fills_the_upper_half_field_with_ones() {
        // Same field, but bit 55 set, so the stripped pointer is the sign
        // extension of that bit: 0x00ff_... rather than 0x0000_...
        let pauth = PointerAuthentication::with_pac_mask(0x00ff_0000_0000_0000);
        let signed = 0x0092_0000_0000_1000u64;
        assert_ne!(signed & (1 << REGION_BIT), 0);
        assert_eq!(pauth.strip(signed), 0x00ff_0000_0000_1000);
        assert_eq!(pauth.strip(pauth.strip(signed)), 0x00ff_0000_0000_1000);
    }

    #[test]
    fn stripping_never_changes_bit_55() {
        let pauth = PointerAuthentication::with_pac_mask(0x00ff_0000_0000_0000);
        for pointer in [
            0x0000_0000_0000_0000u64,
            0x0080_0000_0000_0000,
            0x007f_ffff_ffff_ffff,
            0x00ff_ffff_ffff_ffff,
            0x0012_3456_789a_bcde,
            0xffff_ffff_ffff_ffff,
        ] {
            let stripped = pauth.strip(pointer);
            assert_eq!(
                stripped & (1 << REGION_BIT),
                pointer & (1 << REGION_BIT),
                "{pointer:#x} changed region"
            );
        }
    }

    #[test]
    fn a_signed_pointer_round_trip_returns_the_original_under_this_runtime() {
        // PACIA is the identity here, so signing and stripping compose to the
        // identity; this is the property the existing decoder relies on.
        let pauth = PointerAuthentication::unsigned();
        for pointer in [0x0000_0001_0000_3f40u64, 0xffff_ffff_0000_1234] {
            let signed = pointer; // PACIA is the identity in this runtime
            assert_eq!(pauth.strip(signed), pointer);
        }
    }
}
