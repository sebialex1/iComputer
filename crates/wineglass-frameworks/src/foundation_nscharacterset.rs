//! `NSCharacterSet` semantics: the documented standard sets, membership tests,
//! inversion, superset/plane queries and the mutable set's edits.
//!
//! Apple defines every standard set in terms of Unicode general categories, so
//! membership here is answered from a bundled copy of the Unicode Character
//! Database instead of hand-written guesses
//! (<https://developer.apple.com/documentation/foundation/nscharacterset>).
//! The definitions this module follows, all from Apple's reference:
//!
//! * `whitespaceCharacterSet` — general category `Zs` plus `U+0009`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/whitespaces>).
//! * `whitespaceAndNewlineCharacterSet` — `Z*`, `U+000A`–`U+000D`, `U+0085`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/whitespacesandnewlines>).
//! * `newlineCharacterSet` — `U+000A`–`U+000D`, `U+0085`, `U+2028`, `U+2029`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/newlines>).
//! * `letterCharacterSet` — `L*` & `M*`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/letters>).
//! * `uppercaseLetterCharacterSet` — `Lu` and `Lt`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/uppercaseletters>).
//! * `lowercaseLetterCharacterSet` — `Ll`.
//! * `capitalizedLetterCharacterSet` — `Lt`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/capitalizedletters>).
//! * `alphanumericCharacterSet` — `L*`, `M*`, `N*`.
//! * `decimalDigitCharacterSet` — `Nd`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/decimaldigits>).
//! * `punctuationCharacterSet` — `P*`.
//! * `symbolCharacterSet` — `S*`.
//! * `controlCharacterSet` — `Cc` and `Cf`
//!   (<https://developer.apple.com/documentation/foundation/nscharacterset/controlcharacters>).
//! * `illegalCharacterSet` — the Unicode noncharacters.
//!
//! Category membership comes from Unicode 18.0.0 `DerivedGeneralCategory.txt`
//! (<https://www.unicode.org/Public/UCD/latest/ucd/extracted/DerivedGeneralCategory.txt>).
//! Apple ships its own copy of the Unicode database, so a character whose
//! category changed in a later Unicode version answers per this table rather
//! than per the SDK's; `illegalCharacterSet` models the documented
//! noncharacters but not "unassigned since Unicode 3.2".
//!
//! Representation: a set is a sorted list of disjoint inclusive scalar ranges,
//! so a standard set is a few hundred integers rather than a 128 KB bitmap, and
//! inversion stays a range complement.
use std::cmp::Ordering;

/// Highest Unicode scalar value.
const MAX_SCALAR: u32 = 0x0010_FFFF;

// General_Category codes; the tag stored in `CATEGORY_RANGES`.
const CAT_LU: u8 = 0;
const CAT_LL: u8 = 1;
const CAT_LT: u8 = 2;
const CAT_LM: u8 = 3;
const CAT_LO: u8 = 4;
const CAT_MN: u8 = 5;
const CAT_MC: u8 = 6;
const CAT_ME: u8 = 7;
const CAT_ND: u8 = 8;
const CAT_NL: u8 = 9;
const CAT_NO: u8 = 10;
const CAT_PC: u8 = 11;
const CAT_PD: u8 = 12;
const CAT_PS: u8 = 13;
const CAT_PE: u8 = 14;
const CAT_PI: u8 = 15;
const CAT_PF: u8 = 16;
const CAT_PO: u8 = 17;
const CAT_SM: u8 = 18;
const CAT_SC: u8 = 19;
const CAT_SK: u8 = 20;
const CAT_SO: u8 = 21;
const CAT_ZS: u8 = 22;
const CAT_ZL: u8 = 23;
const CAT_ZP: u8 = 24;
const CAT_CC: u8 = 25;
const CAT_CF: u8 = 26;

/// One bit per general category, for the group masks below.
const fn cat(code: u8) -> u32 {
    1 << code
}

/// `L*` & `M*` — the documented `letterCharacterSet`.
const LETTER_GROUPS: u32 = cat(CAT_LU)
    | cat(CAT_LL)
    | cat(CAT_LT)
    | cat(CAT_LM)
    | cat(CAT_LO)
    | cat(CAT_MN)
    | cat(CAT_MC)
    | cat(CAT_ME);
/// `N*`, the numeric categories `alphanumericCharacterSet` adds to letters.
const NUMBER_GROUPS: u32 = cat(CAT_ND) | cat(CAT_NL) | cat(CAT_NO);
/// `P*`.
const PUNCTUATION_GROUPS: u32 =
    cat(CAT_PC) | cat(CAT_PD) | cat(CAT_PS) | cat(CAT_PE) | cat(CAT_PI) | cat(CAT_PF) | cat(CAT_PO);
/// `S*`.
const SYMBOL_GROUPS: u32 = cat(CAT_SM) | cat(CAT_SC) | cat(CAT_SK) | cat(CAT_SO);
/// `Z*` — the separator categories, used by whitespace-and-newline.
const SEPARATOR_GROUPS: u32 = cat(CAT_ZS) | cat(CAT_ZL) | cat(CAT_ZP);
/// `Cc` & `Cf`.
const CONTROL_GROUPS: u32 = cat(CAT_CC) | cat(CAT_CF);

/// The documented newline characters.
const NEWLINE_RANGES: &[(u32, u32)] = &[(0x000A, 0x000D), (0x0085, 0x0085), (0x2028, 0x2029)];
/// `CHARACTER TABULATION`, the one non-`Zs` member of `whitespaceCharacterSet`.
const TAB_RANGE: &[(u32, u32)] = &[(0x0009, 0x0009)];

// Unicode 18.0.0 General_Category ranges (DerivedGeneralCategory.txt).
static CATEGORY_RANGES: [(u32, u32, u8); 3463] = [
    (0x0000, 0x001F, CAT_CC),
    (0x0020, 0x0020, CAT_ZS),
    (0x0021, 0x0023, CAT_PO),
    (0x0024, 0x0024, CAT_SC),
    (0x0025, 0x0027, CAT_PO),
    (0x0028, 0x0028, CAT_PS),
    (0x0029, 0x0029, CAT_PE),
    (0x002A, 0x002A, CAT_PO),
    (0x002B, 0x002B, CAT_SM),
    (0x002C, 0x002C, CAT_PO),
    (0x002D, 0x002D, CAT_PD),
    (0x002E, 0x002F, CAT_PO),
    (0x0030, 0x0039, CAT_ND),
    (0x003A, 0x003B, CAT_PO),
    (0x003C, 0x003E, CAT_SM),
    (0x003F, 0x0040, CAT_PO),
    (0x0041, 0x005A, CAT_LU),
    (0x005B, 0x005B, CAT_PS),
    (0x005C, 0x005C, CAT_PO),
    (0x005D, 0x005D, CAT_PE),
    (0x005E, 0x005E, CAT_SK),
    (0x005F, 0x005F, CAT_PC),
    (0x0060, 0x0060, CAT_SK),
    (0x0061, 0x007A, CAT_LL),
    (0x007B, 0x007B, CAT_PS),
    (0x007C, 0x007C, CAT_SM),
    (0x007D, 0x007D, CAT_PE),
    (0x007E, 0x007E, CAT_SM),
    (0x007F, 0x009F, CAT_CC),
    (0x00A0, 0x00A0, CAT_ZS),
    (0x00A1, 0x00A1, CAT_PO),
    (0x00A2, 0x00A5, CAT_SC),
    (0x00A6, 0x00A6, CAT_SO),
    (0x00A7, 0x00A7, CAT_PO),
    (0x00A8, 0x00A8, CAT_SK),
    (0x00A9, 0x00A9, CAT_SO),
    (0x00AA, 0x00AA, CAT_LO),
    (0x00AB, 0x00AB, CAT_PI),
    (0x00AC, 0x00AC, CAT_SM),
    (0x00AD, 0x00AD, CAT_CF),
    (0x00AE, 0x00AE, CAT_SO),
    (0x00AF, 0x00AF, CAT_SK),
    (0x00B0, 0x00B0, CAT_SO),
    (0x00B1, 0x00B1, CAT_SM),
    (0x00B2, 0x00B3, CAT_NO),
    (0x00B4, 0x00B4, CAT_SK),
    (0x00B5, 0x00B5, CAT_LL),
    (0x00B6, 0x00B7, CAT_PO),
    (0x00B8, 0x00B8, CAT_SK),
    (0x00B9, 0x00B9, CAT_NO),
    (0x00BA, 0x00BA, CAT_LO),
    (0x00BB, 0x00BB, CAT_PF),
    (0x00BC, 0x00BE, CAT_NO),
    (0x00BF, 0x00BF, CAT_PO),
    (0x00C0, 0x00D6, CAT_LU),
    (0x00D7, 0x00D7, CAT_SM),
    (0x00D8, 0x00DE, CAT_LU),
    (0x00DF, 0x00F6, CAT_LL),
    (0x00F7, 0x00F7, CAT_SM),
    (0x00F8, 0x00FF, CAT_LL),
    (0x0100, 0x0100, CAT_LU),
    (0x0101, 0x0101, CAT_LL),
    (0x0102, 0x0102, CAT_LU),
    (0x0103, 0x0103, CAT_LL),
    (0x0104, 0x0104, CAT_LU),
    (0x0105, 0x0105, CAT_LL),
    (0x0106, 0x0106, CAT_LU),
    (0x0107, 0x0107, CAT_LL),
    (0x0108, 0x0108, CAT_LU),
    (0x0109, 0x0109, CAT_LL),
    (0x010A, 0x010A, CAT_LU),
    (0x010B, 0x010B, CAT_LL),
    (0x010C, 0x010C, CAT_LU),
    (0x010D, 0x010D, CAT_LL),
    (0x010E, 0x010E, CAT_LU),
    (0x010F, 0x010F, CAT_LL),
    (0x0110, 0x0110, CAT_LU),
    (0x0111, 0x0111, CAT_LL),
    (0x0112, 0x0112, CAT_LU),
    (0x0113, 0x0113, CAT_LL),
    (0x0114, 0x0114, CAT_LU),
    (0x0115, 0x0115, CAT_LL),
    (0x0116, 0x0116, CAT_LU),
    (0x0117, 0x0117, CAT_LL),
    (0x0118, 0x0118, CAT_LU),
    (0x0119, 0x0119, CAT_LL),
    (0x011A, 0x011A, CAT_LU),
    (0x011B, 0x011B, CAT_LL),
    (0x011C, 0x011C, CAT_LU),
    (0x011D, 0x011D, CAT_LL),
    (0x011E, 0x011E, CAT_LU),
    (0x011F, 0x011F, CAT_LL),
    (0x0120, 0x0120, CAT_LU),
    (0x0121, 0x0121, CAT_LL),
    (0x0122, 0x0122, CAT_LU),
    (0x0123, 0x0123, CAT_LL),
    (0x0124, 0x0124, CAT_LU),
    (0x0125, 0x0125, CAT_LL),
    (0x0126, 0x0126, CAT_LU),
    (0x0127, 0x0127, CAT_LL),
    (0x0128, 0x0128, CAT_LU),
    (0x0129, 0x0129, CAT_LL),
    (0x012A, 0x012A, CAT_LU),
    (0x012B, 0x012B, CAT_LL),
    (0x012C, 0x012C, CAT_LU),
    (0x012D, 0x012D, CAT_LL),
    (0x012E, 0x012E, CAT_LU),
    (0x012F, 0x012F, CAT_LL),
    (0x0130, 0x0130, CAT_LU),
    (0x0131, 0x0131, CAT_LL),
    (0x0132, 0x0132, CAT_LU),
    (0x0133, 0x0133, CAT_LL),
    (0x0134, 0x0134, CAT_LU),
    (0x0135, 0x0135, CAT_LL),
    (0x0136, 0x0136, CAT_LU),
    (0x0137, 0x0138, CAT_LL),
    (0x0139, 0x0139, CAT_LU),
    (0x013A, 0x013A, CAT_LL),
    (0x013B, 0x013B, CAT_LU),
    (0x013C, 0x013C, CAT_LL),
    (0x013D, 0x013D, CAT_LU),
    (0x013E, 0x013E, CAT_LL),
    (0x013F, 0x013F, CAT_LU),
    (0x0140, 0x0140, CAT_LL),
    (0x0141, 0x0141, CAT_LU),
    (0x0142, 0x0142, CAT_LL),
    (0x0143, 0x0143, CAT_LU),
    (0x0144, 0x0144, CAT_LL),
    (0x0145, 0x0145, CAT_LU),
    (0x0146, 0x0146, CAT_LL),
    (0x0147, 0x0147, CAT_LU),
    (0x0148, 0x0149, CAT_LL),
    (0x014A, 0x014A, CAT_LU),
    (0x014B, 0x014B, CAT_LL),
    (0x014C, 0x014C, CAT_LU),
    (0x014D, 0x014D, CAT_LL),
    (0x014E, 0x014E, CAT_LU),
    (0x014F, 0x014F, CAT_LL),
    (0x0150, 0x0150, CAT_LU),
    (0x0151, 0x0151, CAT_LL),
    (0x0152, 0x0152, CAT_LU),
    (0x0153, 0x0153, CAT_LL),
    (0x0154, 0x0154, CAT_LU),
    (0x0155, 0x0155, CAT_LL),
    (0x0156, 0x0156, CAT_LU),
    (0x0157, 0x0157, CAT_LL),
    (0x0158, 0x0158, CAT_LU),
    (0x0159, 0x0159, CAT_LL),
    (0x015A, 0x015A, CAT_LU),
    (0x015B, 0x015B, CAT_LL),
    (0x015C, 0x015C, CAT_LU),
    (0x015D, 0x015D, CAT_LL),
    (0x015E, 0x015E, CAT_LU),
    (0x015F, 0x015F, CAT_LL),
    (0x0160, 0x0160, CAT_LU),
    (0x0161, 0x0161, CAT_LL),
    (0x0162, 0x0162, CAT_LU),
    (0x0163, 0x0163, CAT_LL),
    (0x0164, 0x0164, CAT_LU),
    (0x0165, 0x0165, CAT_LL),
    (0x0166, 0x0166, CAT_LU),
    (0x0167, 0x0167, CAT_LL),
    (0x0168, 0x0168, CAT_LU),
    (0x0169, 0x0169, CAT_LL),
    (0x016A, 0x016A, CAT_LU),
    (0x016B, 0x016B, CAT_LL),
    (0x016C, 0x016C, CAT_LU),
    (0x016D, 0x016D, CAT_LL),
    (0x016E, 0x016E, CAT_LU),
    (0x016F, 0x016F, CAT_LL),
    (0x0170, 0x0170, CAT_LU),
    (0x0171, 0x0171, CAT_LL),
    (0x0172, 0x0172, CAT_LU),
    (0x0173, 0x0173, CAT_LL),
    (0x0174, 0x0174, CAT_LU),
    (0x0175, 0x0175, CAT_LL),
    (0x0176, 0x0176, CAT_LU),
    (0x0177, 0x0177, CAT_LL),
    (0x0178, 0x0179, CAT_LU),
    (0x017A, 0x017A, CAT_LL),
    (0x017B, 0x017B, CAT_LU),
    (0x017C, 0x017C, CAT_LL),
    (0x017D, 0x017D, CAT_LU),
    (0x017E, 0x0180, CAT_LL),
    (0x0181, 0x0182, CAT_LU),
    (0x0183, 0x0183, CAT_LL),
    (0x0184, 0x0184, CAT_LU),
    (0x0185, 0x0185, CAT_LL),
    (0x0186, 0x0187, CAT_LU),
    (0x0188, 0x0188, CAT_LL),
    (0x0189, 0x018B, CAT_LU),
    (0x018C, 0x018D, CAT_LL),
    (0x018E, 0x0191, CAT_LU),
    (0x0192, 0x0192, CAT_LL),
    (0x0193, 0x0194, CAT_LU),
    (0x0195, 0x0195, CAT_LL),
    (0x0196, 0x0198, CAT_LU),
    (0x0199, 0x019B, CAT_LL),
    (0x019C, 0x019D, CAT_LU),
    (0x019E, 0x019E, CAT_LL),
    (0x019F, 0x01A0, CAT_LU),
    (0x01A1, 0x01A1, CAT_LL),
    (0x01A2, 0x01A2, CAT_LU),
    (0x01A3, 0x01A3, CAT_LL),
    (0x01A4, 0x01A4, CAT_LU),
    (0x01A5, 0x01A5, CAT_LL),
    (0x01A6, 0x01A7, CAT_LU),
    (0x01A8, 0x01A8, CAT_LL),
    (0x01A9, 0x01A9, CAT_LU),
    (0x01AA, 0x01AB, CAT_LL),
    (0x01AC, 0x01AC, CAT_LU),
    (0x01AD, 0x01AD, CAT_LL),
    (0x01AE, 0x01AF, CAT_LU),
    (0x01B0, 0x01B0, CAT_LL),
    (0x01B1, 0x01B3, CAT_LU),
    (0x01B4, 0x01B4, CAT_LL),
    (0x01B5, 0x01B5, CAT_LU),
    (0x01B6, 0x01B6, CAT_LL),
    (0x01B7, 0x01B8, CAT_LU),
    (0x01B9, 0x01BA, CAT_LL),
    (0x01BB, 0x01BB, CAT_LO),
    (0x01BC, 0x01BC, CAT_LU),
    (0x01BD, 0x01BF, CAT_LL),
    (0x01C0, 0x01C3, CAT_LO),
    (0x01C4, 0x01C4, CAT_LU),
    (0x01C5, 0x01C5, CAT_LT),
    (0x01C6, 0x01C6, CAT_LL),
    (0x01C7, 0x01C7, CAT_LU),
    (0x01C8, 0x01C8, CAT_LT),
    (0x01C9, 0x01C9, CAT_LL),
    (0x01CA, 0x01CA, CAT_LU),
    (0x01CB, 0x01CB, CAT_LT),
    (0x01CC, 0x01CC, CAT_LL),
    (0x01CD, 0x01CD, CAT_LU),
    (0x01CE, 0x01CE, CAT_LL),
    (0x01CF, 0x01CF, CAT_LU),
    (0x01D0, 0x01D0, CAT_LL),
    (0x01D1, 0x01D1, CAT_LU),
    (0x01D2, 0x01D2, CAT_LL),
    (0x01D3, 0x01D3, CAT_LU),
    (0x01D4, 0x01D4, CAT_LL),
    (0x01D5, 0x01D5, CAT_LU),
    (0x01D6, 0x01D6, CAT_LL),
    (0x01D7, 0x01D7, CAT_LU),
    (0x01D8, 0x01D8, CAT_LL),
    (0x01D9, 0x01D9, CAT_LU),
    (0x01DA, 0x01DA, CAT_LL),
    (0x01DB, 0x01DB, CAT_LU),
    (0x01DC, 0x01DD, CAT_LL),
    (0x01DE, 0x01DE, CAT_LU),
    (0x01DF, 0x01DF, CAT_LL),
    (0x01E0, 0x01E0, CAT_LU),
    (0x01E1, 0x01E1, CAT_LL),
    (0x01E2, 0x01E2, CAT_LU),
    (0x01E3, 0x01E3, CAT_LL),
    (0x01E4, 0x01E4, CAT_LU),
    (0x01E5, 0x01E5, CAT_LL),
    (0x01E6, 0x01E6, CAT_LU),
    (0x01E7, 0x01E7, CAT_LL),
    (0x01E8, 0x01E8, CAT_LU),
    (0x01E9, 0x01E9, CAT_LL),
    (0x01EA, 0x01EA, CAT_LU),
    (0x01EB, 0x01EB, CAT_LL),
    (0x01EC, 0x01EC, CAT_LU),
    (0x01ED, 0x01ED, CAT_LL),
    (0x01EE, 0x01EE, CAT_LU),
    (0x01EF, 0x01F0, CAT_LL),
    (0x01F1, 0x01F1, CAT_LU),
    (0x01F2, 0x01F2, CAT_LT),
    (0x01F3, 0x01F3, CAT_LL),
    (0x01F4, 0x01F4, CAT_LU),
    (0x01F5, 0x01F5, CAT_LL),
    (0x01F6, 0x01F8, CAT_LU),
    (0x01F9, 0x01F9, CAT_LL),
    (0x01FA, 0x01FA, CAT_LU),
    (0x01FB, 0x01FB, CAT_LL),
    (0x01FC, 0x01FC, CAT_LU),
    (0x01FD, 0x01FD, CAT_LL),
    (0x01FE, 0x01FE, CAT_LU),
    (0x01FF, 0x01FF, CAT_LL),
    (0x0200, 0x0200, CAT_LU),
    (0x0201, 0x0201, CAT_LL),
    (0x0202, 0x0202, CAT_LU),
    (0x0203, 0x0203, CAT_LL),
    (0x0204, 0x0204, CAT_LU),
    (0x0205, 0x0205, CAT_LL),
    (0x0206, 0x0206, CAT_LU),
    (0x0207, 0x0207, CAT_LL),
    (0x0208, 0x0208, CAT_LU),
    (0x0209, 0x0209, CAT_LL),
    (0x020A, 0x020A, CAT_LU),
    (0x020B, 0x020B, CAT_LL),
    (0x020C, 0x020C, CAT_LU),
    (0x020D, 0x020D, CAT_LL),
    (0x020E, 0x020E, CAT_LU),
    (0x020F, 0x020F, CAT_LL),
    (0x0210, 0x0210, CAT_LU),
    (0x0211, 0x0211, CAT_LL),
    (0x0212, 0x0212, CAT_LU),
    (0x0213, 0x0213, CAT_LL),
    (0x0214, 0x0214, CAT_LU),
    (0x0215, 0x0215, CAT_LL),
    (0x0216, 0x0216, CAT_LU),
    (0x0217, 0x0217, CAT_LL),
    (0x0218, 0x0218, CAT_LU),
    (0x0219, 0x0219, CAT_LL),
    (0x021A, 0x021A, CAT_LU),
    (0x021B, 0x021B, CAT_LL),
    (0x021C, 0x021C, CAT_LU),
    (0x021D, 0x021D, CAT_LL),
    (0x021E, 0x021E, CAT_LU),
    (0x021F, 0x021F, CAT_LL),
    (0x0220, 0x0220, CAT_LU),
    (0x0221, 0x0221, CAT_LL),
    (0x0222, 0x0222, CAT_LU),
    (0x0223, 0x0223, CAT_LL),
    (0x0224, 0x0224, CAT_LU),
    (0x0225, 0x0225, CAT_LL),
    (0x0226, 0x0226, CAT_LU),
    (0x0227, 0x0227, CAT_LL),
    (0x0228, 0x0228, CAT_LU),
    (0x0229, 0x0229, CAT_LL),
    (0x022A, 0x022A, CAT_LU),
    (0x022B, 0x022B, CAT_LL),
    (0x022C, 0x022C, CAT_LU),
    (0x022D, 0x022D, CAT_LL),
    (0x022E, 0x022E, CAT_LU),
    (0x022F, 0x022F, CAT_LL),
    (0x0230, 0x0230, CAT_LU),
    (0x0231, 0x0231, CAT_LL),
    (0x0232, 0x0232, CAT_LU),
    (0x0233, 0x0239, CAT_LL),
    (0x023A, 0x023B, CAT_LU),
    (0x023C, 0x023C, CAT_LL),
    (0x023D, 0x023E, CAT_LU),
    (0x023F, 0x0240, CAT_LL),
    (0x0241, 0x0241, CAT_LU),
    (0x0242, 0x0242, CAT_LL),
    (0x0243, 0x0246, CAT_LU),
    (0x0247, 0x0247, CAT_LL),
    (0x0248, 0x0248, CAT_LU),
    (0x0249, 0x0249, CAT_LL),
    (0x024A, 0x024A, CAT_LU),
    (0x024B, 0x024B, CAT_LL),
    (0x024C, 0x024C, CAT_LU),
    (0x024D, 0x024D, CAT_LL),
    (0x024E, 0x024E, CAT_LU),
    (0x024F, 0x0293, CAT_LL),
    (0x0294, 0x0295, CAT_LO),
    (0x0296, 0x02AF, CAT_LL),
    (0x02B0, 0x02C1, CAT_LM),
    (0x02C2, 0x02C5, CAT_SK),
    (0x02C6, 0x02D1, CAT_LM),
    (0x02D2, 0x02DF, CAT_SK),
    (0x02E0, 0x02E4, CAT_LM),
    (0x02E5, 0x02EB, CAT_SK),
    (0x02EC, 0x02EC, CAT_LM),
    (0x02ED, 0x02ED, CAT_SK),
    (0x02EE, 0x02EE, CAT_LM),
    (0x02EF, 0x02FF, CAT_SK),
    (0x0300, 0x036F, CAT_MN),
    (0x0370, 0x0370, CAT_LU),
    (0x0371, 0x0371, CAT_LL),
    (0x0372, 0x0372, CAT_LU),
    (0x0373, 0x0373, CAT_LL),
    (0x0374, 0x0374, CAT_LM),
    (0x0375, 0x0375, CAT_SK),
    (0x0376, 0x0376, CAT_LU),
    (0x0377, 0x0377, CAT_LL),
    (0x037A, 0x037A, CAT_LM),
    (0x037B, 0x037D, CAT_LL),
    (0x037E, 0x037E, CAT_PO),
    (0x037F, 0x037F, CAT_LU),
    (0x0384, 0x0385, CAT_SK),
    (0x0386, 0x0386, CAT_LU),
    (0x0387, 0x0387, CAT_PO),
    (0x0388, 0x038A, CAT_LU),
    (0x038C, 0x038C, CAT_LU),
    (0x038E, 0x038F, CAT_LU),
    (0x0390, 0x0390, CAT_LL),
    (0x0391, 0x03A1, CAT_LU),
    (0x03A3, 0x03AB, CAT_LU),
    (0x03AC, 0x03CE, CAT_LL),
    (0x03CF, 0x03CF, CAT_LU),
    (0x03D0, 0x03D1, CAT_LL),
    (0x03D2, 0x03D4, CAT_LU),
    (0x03D5, 0x03D7, CAT_LL),
    (0x03D8, 0x03D8, CAT_LU),
    (0x03D9, 0x03D9, CAT_LL),
    (0x03DA, 0x03DA, CAT_LU),
    (0x03DB, 0x03DB, CAT_LL),
    (0x03DC, 0x03DC, CAT_LU),
    (0x03DD, 0x03DD, CAT_LL),
    (0x03DE, 0x03DE, CAT_LU),
    (0x03DF, 0x03DF, CAT_LL),
    (0x03E0, 0x03E0, CAT_LU),
    (0x03E1, 0x03E1, CAT_LL),
    (0x03E2, 0x03E2, CAT_LU),
    (0x03E3, 0x03E3, CAT_LL),
    (0x03E4, 0x03E4, CAT_LU),
    (0x03E5, 0x03E5, CAT_LL),
    (0x03E6, 0x03E6, CAT_LU),
    (0x03E7, 0x03E7, CAT_LL),
    (0x03E8, 0x03E8, CAT_LU),
    (0x03E9, 0x03E9, CAT_LL),
    (0x03EA, 0x03EA, CAT_LU),
    (0x03EB, 0x03EB, CAT_LL),
    (0x03EC, 0x03EC, CAT_LU),
    (0x03ED, 0x03ED, CAT_LL),
    (0x03EE, 0x03EE, CAT_LU),
    (0x03EF, 0x03F3, CAT_LL),
    (0x03F4, 0x03F4, CAT_LU),
    (0x03F5, 0x03F5, CAT_LL),
    (0x03F6, 0x03F6, CAT_SM),
    (0x03F7, 0x03F7, CAT_LU),
    (0x03F8, 0x03F8, CAT_LL),
    (0x03F9, 0x03FA, CAT_LU),
    (0x03FB, 0x03FC, CAT_LL),
    (0x03FD, 0x042F, CAT_LU),
    (0x0430, 0x045F, CAT_LL),
    (0x0460, 0x0460, CAT_LU),
    (0x0461, 0x0461, CAT_LL),
    (0x0462, 0x0462, CAT_LU),
    (0x0463, 0x0463, CAT_LL),
    (0x0464, 0x0464, CAT_LU),
    (0x0465, 0x0465, CAT_LL),
    (0x0466, 0x0466, CAT_LU),
    (0x0467, 0x0467, CAT_LL),
    (0x0468, 0x0468, CAT_LU),
    (0x0469, 0x0469, CAT_LL),
    (0x046A, 0x046A, CAT_LU),
    (0x046B, 0x046B, CAT_LL),
    (0x046C, 0x046C, CAT_LU),
    (0x046D, 0x046D, CAT_LL),
    (0x046E, 0x046E, CAT_LU),
    (0x046F, 0x046F, CAT_LL),
    (0x0470, 0x0470, CAT_LU),
    (0x0471, 0x0471, CAT_LL),
    (0x0472, 0x0472, CAT_LU),
    (0x0473, 0x0473, CAT_LL),
    (0x0474, 0x0474, CAT_LU),
    (0x0475, 0x0475, CAT_LL),
    (0x0476, 0x0476, CAT_LU),
    (0x0477, 0x0477, CAT_LL),
    (0x0478, 0x0478, CAT_LU),
    (0x0479, 0x0479, CAT_LL),
    (0x047A, 0x047A, CAT_LU),
    (0x047B, 0x047B, CAT_LL),
    (0x047C, 0x047C, CAT_LU),
    (0x047D, 0x047D, CAT_LL),
    (0x047E, 0x047E, CAT_LU),
    (0x047F, 0x047F, CAT_LL),
    (0x0480, 0x0480, CAT_LU),
    (0x0481, 0x0481, CAT_LL),
    (0x0482, 0x0482, CAT_SO),
    (0x0483, 0x0487, CAT_MN),
    (0x0488, 0x0489, CAT_ME),
    (0x048A, 0x048A, CAT_LU),
    (0x048B, 0x048B, CAT_LL),
    (0x048C, 0x048C, CAT_LU),
    (0x048D, 0x048D, CAT_LL),
    (0x048E, 0x048E, CAT_LU),
    (0x048F, 0x048F, CAT_LL),
    (0x0490, 0x0490, CAT_LU),
    (0x0491, 0x0491, CAT_LL),
    (0x0492, 0x0492, CAT_LU),
    (0x0493, 0x0493, CAT_LL),
    (0x0494, 0x0494, CAT_LU),
    (0x0495, 0x0495, CAT_LL),
    (0x0496, 0x0496, CAT_LU),
    (0x0497, 0x0497, CAT_LL),
    (0x0498, 0x0498, CAT_LU),
    (0x0499, 0x0499, CAT_LL),
    (0x049A, 0x049A, CAT_LU),
    (0x049B, 0x049B, CAT_LL),
    (0x049C, 0x049C, CAT_LU),
    (0x049D, 0x049D, CAT_LL),
    (0x049E, 0x049E, CAT_LU),
    (0x049F, 0x049F, CAT_LL),
    (0x04A0, 0x04A0, CAT_LU),
    (0x04A1, 0x04A1, CAT_LL),
    (0x04A2, 0x04A2, CAT_LU),
    (0x04A3, 0x04A3, CAT_LL),
    (0x04A4, 0x04A4, CAT_LU),
    (0x04A5, 0x04A5, CAT_LL),
    (0x04A6, 0x04A6, CAT_LU),
    (0x04A7, 0x04A7, CAT_LL),
    (0x04A8, 0x04A8, CAT_LU),
    (0x04A9, 0x04A9, CAT_LL),
    (0x04AA, 0x04AA, CAT_LU),
    (0x04AB, 0x04AB, CAT_LL),
    (0x04AC, 0x04AC, CAT_LU),
    (0x04AD, 0x04AD, CAT_LL),
    (0x04AE, 0x04AE, CAT_LU),
    (0x04AF, 0x04AF, CAT_LL),
    (0x04B0, 0x04B0, CAT_LU),
    (0x04B1, 0x04B1, CAT_LL),
    (0x04B2, 0x04B2, CAT_LU),
    (0x04B3, 0x04B3, CAT_LL),
    (0x04B4, 0x04B4, CAT_LU),
    (0x04B5, 0x04B5, CAT_LL),
    (0x04B6, 0x04B6, CAT_LU),
    (0x04B7, 0x04B7, CAT_LL),
    (0x04B8, 0x04B8, CAT_LU),
    (0x04B9, 0x04B9, CAT_LL),
    (0x04BA, 0x04BA, CAT_LU),
    (0x04BB, 0x04BB, CAT_LL),
    (0x04BC, 0x04BC, CAT_LU),
    (0x04BD, 0x04BD, CAT_LL),
    (0x04BE, 0x04BE, CAT_LU),
    (0x04BF, 0x04BF, CAT_LL),
    (0x04C0, 0x04C1, CAT_LU),
    (0x04C2, 0x04C2, CAT_LL),
    (0x04C3, 0x04C3, CAT_LU),
    (0x04C4, 0x04C4, CAT_LL),
    (0x04C5, 0x04C5, CAT_LU),
    (0x04C6, 0x04C6, CAT_LL),
    (0x04C7, 0x04C7, CAT_LU),
    (0x04C8, 0x04C8, CAT_LL),
    (0x04C9, 0x04C9, CAT_LU),
    (0x04CA, 0x04CA, CAT_LL),
    (0x04CB, 0x04CB, CAT_LU),
    (0x04CC, 0x04CC, CAT_LL),
    (0x04CD, 0x04CD, CAT_LU),
    (0x04CE, 0x04CF, CAT_LL),
    (0x04D0, 0x04D0, CAT_LU),
    (0x04D1, 0x04D1, CAT_LL),
    (0x04D2, 0x04D2, CAT_LU),
    (0x04D3, 0x04D3, CAT_LL),
    (0x04D4, 0x04D4, CAT_LU),
    (0x04D5, 0x04D5, CAT_LL),
    (0x04D6, 0x04D6, CAT_LU),
    (0x04D7, 0x04D7, CAT_LL),
    (0x04D8, 0x04D8, CAT_LU),
    (0x04D9, 0x04D9, CAT_LL),
    (0x04DA, 0x04DA, CAT_LU),
    (0x04DB, 0x04DB, CAT_LL),
    (0x04DC, 0x04DC, CAT_LU),
    (0x04DD, 0x04DD, CAT_LL),
    (0x04DE, 0x04DE, CAT_LU),
    (0x04DF, 0x04DF, CAT_LL),
    (0x04E0, 0x04E0, CAT_LU),
    (0x04E1, 0x04E1, CAT_LL),
    (0x04E2, 0x04E2, CAT_LU),
    (0x04E3, 0x04E3, CAT_LL),
    (0x04E4, 0x04E4, CAT_LU),
    (0x04E5, 0x04E5, CAT_LL),
    (0x04E6, 0x04E6, CAT_LU),
    (0x04E7, 0x04E7, CAT_LL),
    (0x04E8, 0x04E8, CAT_LU),
    (0x04E9, 0x04E9, CAT_LL),
    (0x04EA, 0x04EA, CAT_LU),
    (0x04EB, 0x04EB, CAT_LL),
    (0x04EC, 0x04EC, CAT_LU),
    (0x04ED, 0x04ED, CAT_LL),
    (0x04EE, 0x04EE, CAT_LU),
    (0x04EF, 0x04EF, CAT_LL),
    (0x04F0, 0x04F0, CAT_LU),
    (0x04F1, 0x04F1, CAT_LL),
    (0x04F2, 0x04F2, CAT_LU),
    (0x04F3, 0x04F3, CAT_LL),
    (0x04F4, 0x04F4, CAT_LU),
    (0x04F5, 0x04F5, CAT_LL),
    (0x04F6, 0x04F6, CAT_LU),
    (0x04F7, 0x04F7, CAT_LL),
    (0x04F8, 0x04F8, CAT_LU),
    (0x04F9, 0x04F9, CAT_LL),
    (0x04FA, 0x04FA, CAT_LU),
    (0x04FB, 0x04FB, CAT_LL),
    (0x04FC, 0x04FC, CAT_LU),
    (0x04FD, 0x04FD, CAT_LL),
    (0x04FE, 0x04FE, CAT_LU),
    (0x04FF, 0x04FF, CAT_LL),
    (0x0500, 0x0500, CAT_LU),
    (0x0501, 0x0501, CAT_LL),
    (0x0502, 0x0502, CAT_LU),
    (0x0503, 0x0503, CAT_LL),
    (0x0504, 0x0504, CAT_LU),
    (0x0505, 0x0505, CAT_LL),
    (0x0506, 0x0506, CAT_LU),
    (0x0507, 0x0507, CAT_LL),
    (0x0508, 0x0508, CAT_LU),
    (0x0509, 0x0509, CAT_LL),
    (0x050A, 0x050A, CAT_LU),
    (0x050B, 0x050B, CAT_LL),
    (0x050C, 0x050C, CAT_LU),
    (0x050D, 0x050D, CAT_LL),
    (0x050E, 0x050E, CAT_LU),
    (0x050F, 0x050F, CAT_LL),
    (0x0510, 0x0510, CAT_LU),
    (0x0511, 0x0511, CAT_LL),
    (0x0512, 0x0512, CAT_LU),
    (0x0513, 0x0513, CAT_LL),
    (0x0514, 0x0514, CAT_LU),
    (0x0515, 0x0515, CAT_LL),
    (0x0516, 0x0516, CAT_LU),
    (0x0517, 0x0517, CAT_LL),
    (0x0518, 0x0518, CAT_LU),
    (0x0519, 0x0519, CAT_LL),
    (0x051A, 0x051A, CAT_LU),
    (0x051B, 0x051B, CAT_LL),
    (0x051C, 0x051C, CAT_LU),
    (0x051D, 0x051D, CAT_LL),
    (0x051E, 0x051E, CAT_LU),
    (0x051F, 0x051F, CAT_LL),
    (0x0520, 0x0520, CAT_LU),
    (0x0521, 0x0521, CAT_LL),
    (0x0522, 0x0522, CAT_LU),
    (0x0523, 0x0523, CAT_LL),
    (0x0524, 0x0524, CAT_LU),
    (0x0525, 0x0525, CAT_LL),
    (0x0526, 0x0526, CAT_LU),
    (0x0527, 0x0527, CAT_LL),
    (0x0528, 0x0528, CAT_LU),
    (0x0529, 0x0529, CAT_LL),
    (0x052A, 0x052A, CAT_LU),
    (0x052B, 0x052B, CAT_LL),
    (0x052C, 0x052C, CAT_LU),
    (0x052D, 0x052D, CAT_LL),
    (0x052E, 0x052E, CAT_LU),
    (0x052F, 0x052F, CAT_LL),
    (0x0531, 0x0556, CAT_LU),
    (0x0558, 0x0559, CAT_LM),
    (0x055A, 0x055F, CAT_PO),
    (0x0560, 0x0588, CAT_LL),
    (0x0589, 0x0589, CAT_PO),
    (0x058A, 0x058A, CAT_PD),
    (0x058B, 0x058C, CAT_LM),
    (0x058D, 0x058E, CAT_SO),
    (0x058F, 0x058F, CAT_SC),
    (0x0591, 0x05BD, CAT_MN),
    (0x05BE, 0x05BE, CAT_PD),
    (0x05BF, 0x05BF, CAT_MN),
    (0x05C0, 0x05C0, CAT_PO),
    (0x05C1, 0x05C2, CAT_MN),
    (0x05C3, 0x05C3, CAT_PO),
    (0x05C4, 0x05C5, CAT_MN),
    (0x05C6, 0x05C6, CAT_PO),
    (0x05C7, 0x05C9, CAT_MN),
    (0x05D0, 0x05EA, CAT_LO),
    (0x05EF, 0x05F2, CAT_LO),
    (0x05F3, 0x05F4, CAT_PO),
    (0x0600, 0x0605, CAT_CF),
    (0x0606, 0x0608, CAT_SM),
    (0x0609, 0x060A, CAT_PO),
    (0x060B, 0x060B, CAT_SC),
    (0x060C, 0x060D, CAT_PO),
    (0x060E, 0x060F, CAT_SO),
    (0x0610, 0x061A, CAT_MN),
    (0x061B, 0x061B, CAT_PO),
    (0x061C, 0x061C, CAT_CF),
    (0x061D, 0x061F, CAT_PO),
    (0x0620, 0x063F, CAT_LO),
    (0x0640, 0x0640, CAT_LM),
    (0x0641, 0x064A, CAT_LO),
    (0x064B, 0x065F, CAT_MN),
    (0x0660, 0x0669, CAT_ND),
    (0x066A, 0x066D, CAT_PO),
    (0x066E, 0x066F, CAT_LO),
    (0x0670, 0x0670, CAT_MN),
    (0x0671, 0x06D3, CAT_LO),
    (0x06D4, 0x06D4, CAT_PO),
    (0x06D5, 0x06D5, CAT_LO),
    (0x06D6, 0x06DC, CAT_MN),
    (0x06DD, 0x06DD, CAT_CF),
    (0x06DE, 0x06DE, CAT_SO),
    (0x06DF, 0x06E4, CAT_MN),
    (0x06E5, 0x06E6, CAT_LM),
    (0x06E7, 0x06E8, CAT_MN),
    (0x06E9, 0x06E9, CAT_SO),
    (0x06EA, 0x06ED, CAT_MN),
    (0x06EE, 0x06EF, CAT_LO),
    (0x06F0, 0x06F9, CAT_ND),
    (0x06FA, 0x06FC, CAT_LO),
    (0x06FD, 0x06FE, CAT_SO),
    (0x06FF, 0x06FF, CAT_LO),
    (0x0700, 0x070D, CAT_PO),
    (0x070F, 0x070F, CAT_CF),
    (0x0710, 0x0710, CAT_LO),
    (0x0711, 0x0711, CAT_MN),
    (0x0712, 0x072F, CAT_LO),
    (0x0730, 0x074A, CAT_MN),
    (0x074D, 0x07A5, CAT_LO),
    (0x07A6, 0x07B0, CAT_MN),
    (0x07B1, 0x07B1, CAT_LO),
    (0x07C0, 0x07C9, CAT_ND),
    (0x07CA, 0x07EA, CAT_LO),
    (0x07EB, 0x07F3, CAT_MN),
    (0x07F4, 0x07F5, CAT_LM),
    (0x07F6, 0x07F6, CAT_SO),
    (0x07F7, 0x07F9, CAT_PO),
    (0x07FA, 0x07FA, CAT_LM),
    (0x07FD, 0x07FD, CAT_MN),
    (0x07FE, 0x07FF, CAT_SC),
    (0x0800, 0x0815, CAT_LO),
    (0x0816, 0x0819, CAT_MN),
    (0x081A, 0x081A, CAT_LM),
    (0x081B, 0x0823, CAT_MN),
    (0x0824, 0x0824, CAT_LM),
    (0x0825, 0x0827, CAT_MN),
    (0x0828, 0x0828, CAT_LM),
    (0x0829, 0x082D, CAT_MN),
    (0x0830, 0x083E, CAT_PO),
    (0x0840, 0x0858, CAT_LO),
    (0x0859, 0x085B, CAT_MN),
    (0x085E, 0x085E, CAT_PO),
    (0x0860, 0x086A, CAT_LO),
    (0x0870, 0x0887, CAT_LO),
    (0x0888, 0x0888, CAT_SK),
    (0x0889, 0x088F, CAT_LO),
    (0x0890, 0x0891, CAT_CF),
    (0x0897, 0x089F, CAT_MN),
    (0x08A0, 0x08C8, CAT_LO),
    (0x08C9, 0x08C9, CAT_LM),
    (0x08CA, 0x08E1, CAT_MN),
    (0x08E2, 0x08E2, CAT_CF),
    (0x08E3, 0x0902, CAT_MN),
    (0x0903, 0x0903, CAT_MC),
    (0x0904, 0x0939, CAT_LO),
    (0x093A, 0x093A, CAT_MN),
    (0x093B, 0x093B, CAT_MC),
    (0x093C, 0x093C, CAT_MN),
    (0x093D, 0x093D, CAT_LO),
    (0x093E, 0x0940, CAT_MC),
    (0x0941, 0x0948, CAT_MN),
    (0x0949, 0x094C, CAT_MC),
    (0x094D, 0x094D, CAT_MN),
    (0x094E, 0x094F, CAT_MC),
    (0x0950, 0x0950, CAT_LO),
    (0x0951, 0x0957, CAT_MN),
    (0x0958, 0x0961, CAT_LO),
    (0x0962, 0x0963, CAT_MN),
    (0x0964, 0x0965, CAT_PO),
    (0x0966, 0x096F, CAT_ND),
    (0x0970, 0x0970, CAT_PO),
    (0x0971, 0x0971, CAT_LM),
    (0x0972, 0x0980, CAT_LO),
    (0x0981, 0x0981, CAT_MN),
    (0x0982, 0x0983, CAT_MC),
    (0x0985, 0x098C, CAT_LO),
    (0x098F, 0x0990, CAT_LO),
    (0x0993, 0x09A8, CAT_LO),
    (0x09AA, 0x09B0, CAT_LO),
    (0x09B2, 0x09B2, CAT_LO),
    (0x09B6, 0x09B9, CAT_LO),
    (0x09BC, 0x09BC, CAT_MN),
    (0x09BD, 0x09BD, CAT_LO),
    (0x09BE, 0x09C0, CAT_MC),
    (0x09C1, 0x09C4, CAT_MN),
    (0x09C7, 0x09C8, CAT_MC),
    (0x09CB, 0x09CC, CAT_MC),
    (0x09CD, 0x09CD, CAT_MN),
    (0x09CE, 0x09CE, CAT_LO),
    (0x09D7, 0x09D7, CAT_MC),
    (0x09DC, 0x09DD, CAT_LO),
    (0x09DF, 0x09E1, CAT_LO),
    (0x09E2, 0x09E3, CAT_MN),
    (0x09E6, 0x09EF, CAT_ND),
    (0x09F0, 0x09F1, CAT_LO),
    (0x09F2, 0x09F3, CAT_SC),
    (0x09F4, 0x09F9, CAT_NO),
    (0x09FA, 0x09FA, CAT_SO),
    (0x09FB, 0x09FB, CAT_SC),
    (0x09FC, 0x09FC, CAT_LO),
    (0x09FD, 0x09FD, CAT_PO),
    (0x09FE, 0x09FE, CAT_MN),
    (0x0A01, 0x0A02, CAT_MN),
    (0x0A03, 0x0A03, CAT_MC),
    (0x0A05, 0x0A0A, CAT_LO),
    (0x0A0F, 0x0A10, CAT_LO),
    (0x0A13, 0x0A28, CAT_LO),
    (0x0A2A, 0x0A30, CAT_LO),
    (0x0A32, 0x0A33, CAT_LO),
    (0x0A35, 0x0A36, CAT_LO),
    (0x0A38, 0x0A39, CAT_LO),
    (0x0A3C, 0x0A3C, CAT_MN),
    (0x0A3E, 0x0A40, CAT_MC),
    (0x0A41, 0x0A42, CAT_MN),
    (0x0A47, 0x0A48, CAT_MN),
    (0x0A4B, 0x0A4D, CAT_MN),
    (0x0A51, 0x0A51, CAT_MN),
    (0x0A59, 0x0A5C, CAT_LO),
    (0x0A5E, 0x0A5E, CAT_LO),
    (0x0A66, 0x0A6F, CAT_ND),
    (0x0A70, 0x0A71, CAT_MN),
    (0x0A72, 0x0A74, CAT_LO),
    (0x0A75, 0x0A75, CAT_MN),
    (0x0A76, 0x0A76, CAT_PO),
    (0x0A81, 0x0A82, CAT_MN),
    (0x0A83, 0x0A83, CAT_MC),
    (0x0A85, 0x0A8D, CAT_LO),
    (0x0A8F, 0x0A91, CAT_LO),
    (0x0A93, 0x0AA8, CAT_LO),
    (0x0AAA, 0x0AB0, CAT_LO),
    (0x0AB2, 0x0AB3, CAT_LO),
    (0x0AB5, 0x0AB9, CAT_LO),
    (0x0ABC, 0x0ABC, CAT_MN),
    (0x0ABD, 0x0ABD, CAT_LO),
    (0x0ABE, 0x0AC0, CAT_MC),
    (0x0AC1, 0x0AC5, CAT_MN),
    (0x0AC7, 0x0AC8, CAT_MN),
    (0x0AC9, 0x0AC9, CAT_MC),
    (0x0ACB, 0x0ACC, CAT_MC),
    (0x0ACD, 0x0ACD, CAT_MN),
    (0x0AD0, 0x0AD0, CAT_LO),
    (0x0AE0, 0x0AE1, CAT_LO),
    (0x0AE2, 0x0AE3, CAT_MN),
    (0x0AE6, 0x0AEF, CAT_ND),
    (0x0AF0, 0x0AF0, CAT_PO),
    (0x0AF1, 0x0AF1, CAT_SC),
    (0x0AF9, 0x0AF9, CAT_LO),
    (0x0AFA, 0x0AFF, CAT_MN),
    (0x0B01, 0x0B01, CAT_MN),
    (0x0B02, 0x0B03, CAT_MC),
    (0x0B05, 0x0B0C, CAT_LO),
    (0x0B0F, 0x0B10, CAT_LO),
    (0x0B13, 0x0B28, CAT_LO),
    (0x0B2A, 0x0B30, CAT_LO),
    (0x0B32, 0x0B33, CAT_LO),
    (0x0B35, 0x0B39, CAT_LO),
    (0x0B3C, 0x0B3C, CAT_MN),
    (0x0B3D, 0x0B3D, CAT_LO),
    (0x0B3E, 0x0B3E, CAT_MC),
    (0x0B3F, 0x0B3F, CAT_MN),
    (0x0B40, 0x0B40, CAT_MC),
    (0x0B41, 0x0B44, CAT_MN),
    (0x0B47, 0x0B48, CAT_MC),
    (0x0B4B, 0x0B4C, CAT_MC),
    (0x0B4D, 0x0B4D, CAT_MN),
    (0x0B53, 0x0B56, CAT_MN),
    (0x0B57, 0x0B57, CAT_MC),
    (0x0B5C, 0x0B5D, CAT_LO),
    (0x0B5F, 0x0B61, CAT_LO),
    (0x0B62, 0x0B63, CAT_MN),
    (0x0B66, 0x0B6F, CAT_ND),
    (0x0B70, 0x0B70, CAT_SO),
    (0x0B71, 0x0B71, CAT_LO),
    (0x0B72, 0x0B77, CAT_NO),
    (0x0B82, 0x0B82, CAT_MN),
    (0x0B83, 0x0B83, CAT_LO),
    (0x0B85, 0x0B8A, CAT_LO),
    (0x0B8E, 0x0B90, CAT_LO),
    (0x0B92, 0x0B95, CAT_LO),
    (0x0B99, 0x0B9A, CAT_LO),
    (0x0B9C, 0x0B9C, CAT_LO),
    (0x0B9E, 0x0B9F, CAT_LO),
    (0x0BA3, 0x0BA4, CAT_LO),
    (0x0BA8, 0x0BAA, CAT_LO),
    (0x0BAE, 0x0BB9, CAT_LO),
    (0x0BBE, 0x0BBF, CAT_MC),
    (0x0BC0, 0x0BC0, CAT_MN),
    (0x0BC1, 0x0BC2, CAT_MC),
    (0x0BC6, 0x0BC8, CAT_MC),
    (0x0BCA, 0x0BCC, CAT_MC),
    (0x0BCD, 0x0BCD, CAT_MN),
    (0x0BD0, 0x0BD0, CAT_LO),
    (0x0BD7, 0x0BD7, CAT_MC),
    (0x0BE6, 0x0BEF, CAT_ND),
    (0x0BF0, 0x0BF2, CAT_NO),
    (0x0BF3, 0x0BF8, CAT_SO),
    (0x0BF9, 0x0BF9, CAT_SC),
    (0x0BFA, 0x0BFA, CAT_SO),
    (0x0C00, 0x0C00, CAT_MN),
    (0x0C01, 0x0C03, CAT_MC),
    (0x0C04, 0x0C04, CAT_MN),
    (0x0C05, 0x0C0C, CAT_LO),
    (0x0C0E, 0x0C10, CAT_LO),
    (0x0C12, 0x0C28, CAT_LO),
    (0x0C2A, 0x0C39, CAT_LO),
    (0x0C3C, 0x0C3C, CAT_MN),
    (0x0C3D, 0x0C3D, CAT_LO),
    (0x0C3E, 0x0C40, CAT_MN),
    (0x0C41, 0x0C44, CAT_MC),
    (0x0C46, 0x0C48, CAT_MN),
    (0x0C4A, 0x0C4D, CAT_MN),
    (0x0C55, 0x0C56, CAT_MN),
    (0x0C58, 0x0C5A, CAT_LO),
    (0x0C5C, 0x0C5D, CAT_LO),
    (0x0C60, 0x0C61, CAT_LO),
    (0x0C62, 0x0C63, CAT_MN),
    (0x0C66, 0x0C6F, CAT_ND),
    (0x0C77, 0x0C77, CAT_PO),
    (0x0C78, 0x0C7E, CAT_NO),
    (0x0C7F, 0x0C7F, CAT_SO),
    (0x0C80, 0x0C80, CAT_LO),
    (0x0C81, 0x0C81, CAT_MN),
    (0x0C82, 0x0C83, CAT_MC),
    (0x0C84, 0x0C84, CAT_PO),
    (0x0C85, 0x0C8C, CAT_LO),
    (0x0C8E, 0x0C90, CAT_LO),
    (0x0C92, 0x0CA8, CAT_LO),
    (0x0CAA, 0x0CB3, CAT_LO),
    (0x0CB5, 0x0CB9, CAT_LO),
    (0x0CBC, 0x0CBC, CAT_MN),
    (0x0CBD, 0x0CBD, CAT_LO),
    (0x0CBE, 0x0CBE, CAT_MC),
    (0x0CBF, 0x0CBF, CAT_MN),
    (0x0CC0, 0x0CC4, CAT_MC),
    (0x0CC6, 0x0CC6, CAT_MN),
    (0x0CC7, 0x0CC8, CAT_MC),
    (0x0CCA, 0x0CCB, CAT_MC),
    (0x0CCC, 0x0CCD, CAT_MN),
    (0x0CD5, 0x0CD6, CAT_MC),
    (0x0CDC, 0x0CDE, CAT_LO),
    (0x0CE0, 0x0CE1, CAT_LO),
    (0x0CE2, 0x0CE3, CAT_MN),
    (0x0CE6, 0x0CEF, CAT_ND),
    (0x0CF1, 0x0CF2, CAT_LO),
    (0x0CF3, 0x0CF3, CAT_MC),
    (0x0D00, 0x0D01, CAT_MN),
    (0x0D02, 0x0D03, CAT_MC),
    (0x0D04, 0x0D0C, CAT_LO),
    (0x0D0E, 0x0D10, CAT_LO),
    (0x0D12, 0x0D3A, CAT_LO),
    (0x0D3B, 0x0D3C, CAT_MN),
    (0x0D3D, 0x0D3D, CAT_LO),
    (0x0D3E, 0x0D40, CAT_MC),
    (0x0D41, 0x0D44, CAT_MN),
    (0x0D46, 0x0D48, CAT_MC),
    (0x0D4A, 0x0D4C, CAT_MC),
    (0x0D4D, 0x0D4D, CAT_MN),
    (0x0D4E, 0x0D4E, CAT_LO),
    (0x0D4F, 0x0D4F, CAT_SO),
    (0x0D54, 0x0D56, CAT_LO),
    (0x0D57, 0x0D57, CAT_MC),
    (0x0D58, 0x0D5E, CAT_NO),
    (0x0D5F, 0x0D61, CAT_LO),
    (0x0D62, 0x0D63, CAT_MN),
    (0x0D66, 0x0D6F, CAT_ND),
    (0x0D70, 0x0D78, CAT_NO),
    (0x0D79, 0x0D79, CAT_SO),
    (0x0D7A, 0x0D7F, CAT_LO),
    (0x0D81, 0x0D81, CAT_MN),
    (0x0D82, 0x0D83, CAT_MC),
    (0x0D85, 0x0D96, CAT_LO),
    (0x0D9A, 0x0DB1, CAT_LO),
    (0x0DB3, 0x0DBB, CAT_LO),
    (0x0DBD, 0x0DBD, CAT_LO),
    (0x0DC0, 0x0DC6, CAT_LO),
    (0x0DCA, 0x0DCA, CAT_MN),
    (0x0DCF, 0x0DD1, CAT_MC),
    (0x0DD2, 0x0DD4, CAT_MN),
    (0x0DD6, 0x0DD6, CAT_MN),
    (0x0DD8, 0x0DDF, CAT_MC),
    (0x0DE6, 0x0DEF, CAT_ND),
    (0x0DF2, 0x0DF3, CAT_MC),
    (0x0DF4, 0x0DF4, CAT_PO),
    (0x0E01, 0x0E30, CAT_LO),
    (0x0E31, 0x0E31, CAT_MN),
    (0x0E32, 0x0E33, CAT_LO),
    (0x0E34, 0x0E3A, CAT_MN),
    (0x0E3F, 0x0E3F, CAT_SC),
    (0x0E40, 0x0E45, CAT_LO),
    (0x0E46, 0x0E46, CAT_LM),
    (0x0E47, 0x0E4E, CAT_MN),
    (0x0E4F, 0x0E4F, CAT_PO),
    (0x0E50, 0x0E59, CAT_ND),
    (0x0E5A, 0x0E5B, CAT_PO),
    (0x0E81, 0x0E82, CAT_LO),
    (0x0E84, 0x0E84, CAT_LO),
    (0x0E86, 0x0E8A, CAT_LO),
    (0x0E8C, 0x0EA3, CAT_LO),
    (0x0EA5, 0x0EA5, CAT_LO),
    (0x0EA7, 0x0EB0, CAT_LO),
    (0x0EB1, 0x0EB1, CAT_MN),
    (0x0EB2, 0x0EB3, CAT_LO),
    (0x0EB4, 0x0EBC, CAT_MN),
    (0x0EBD, 0x0EBD, CAT_LO),
    (0x0EC0, 0x0EC4, CAT_LO),
    (0x0EC6, 0x0EC6, CAT_LM),
    (0x0EC8, 0x0ECE, CAT_MN),
    (0x0ED0, 0x0ED9, CAT_ND),
    (0x0EDC, 0x0EDF, CAT_LO),
    (0x0F00, 0x0F00, CAT_LO),
    (0x0F01, 0x0F03, CAT_SO),
    (0x0F04, 0x0F12, CAT_PO),
    (0x0F13, 0x0F13, CAT_SO),
    (0x0F14, 0x0F14, CAT_PO),
    (0x0F15, 0x0F17, CAT_SO),
    (0x0F18, 0x0F19, CAT_MN),
    (0x0F1A, 0x0F1F, CAT_SO),
    (0x0F20, 0x0F29, CAT_ND),
    (0x0F2A, 0x0F33, CAT_NO),
    (0x0F34, 0x0F34, CAT_SO),
    (0x0F35, 0x0F35, CAT_MN),
    (0x0F36, 0x0F36, CAT_SO),
    (0x0F37, 0x0F37, CAT_MN),
    (0x0F38, 0x0F38, CAT_SO),
    (0x0F39, 0x0F39, CAT_MN),
    (0x0F3A, 0x0F3A, CAT_PS),
    (0x0F3B, 0x0F3B, CAT_PE),
    (0x0F3C, 0x0F3C, CAT_PS),
    (0x0F3D, 0x0F3D, CAT_PE),
    (0x0F3E, 0x0F3F, CAT_MC),
    (0x0F40, 0x0F47, CAT_LO),
    (0x0F49, 0x0F6C, CAT_LO),
    (0x0F71, 0x0F7E, CAT_MN),
    (0x0F7F, 0x0F7F, CAT_MC),
    (0x0F80, 0x0F84, CAT_MN),
    (0x0F85, 0x0F85, CAT_PO),
    (0x0F86, 0x0F87, CAT_MN),
    (0x0F88, 0x0F8C, CAT_LO),
    (0x0F8D, 0x0F97, CAT_MN),
    (0x0F99, 0x0FBC, CAT_MN),
    (0x0FBE, 0x0FC5, CAT_SO),
    (0x0FC6, 0x0FC6, CAT_MN),
    (0x0FC7, 0x0FCC, CAT_SO),
    (0x0FCE, 0x0FCF, CAT_SO),
    (0x0FD0, 0x0FD4, CAT_PO),
    (0x0FD5, 0x0FD8, CAT_SO),
    (0x0FD9, 0x0FDA, CAT_PO),
    (0x1000, 0x102A, CAT_LO),
    (0x102B, 0x102C, CAT_MC),
    (0x102D, 0x1030, CAT_MN),
    (0x1031, 0x1031, CAT_MC),
    (0x1032, 0x1037, CAT_MN),
    (0x1038, 0x1038, CAT_MC),
    (0x1039, 0x103A, CAT_MN),
    (0x103B, 0x103C, CAT_MC),
    (0x103D, 0x103E, CAT_MN),
    (0x103F, 0x103F, CAT_LO),
    (0x1040, 0x1049, CAT_ND),
    (0x104A, 0x104F, CAT_PO),
    (0x1050, 0x1055, CAT_LO),
    (0x1056, 0x1057, CAT_MC),
    (0x1058, 0x1059, CAT_MN),
    (0x105A, 0x105D, CAT_LO),
    (0x105E, 0x1060, CAT_MN),
    (0x1061, 0x1061, CAT_LO),
    (0x1062, 0x1064, CAT_MC),
    (0x1065, 0x1066, CAT_LO),
    (0x1067, 0x106D, CAT_MC),
    (0x106E, 0x1070, CAT_LO),
    (0x1071, 0x1074, CAT_MN),
    (0x1075, 0x1081, CAT_LO),
    (0x1082, 0x1082, CAT_MN),
    (0x1083, 0x1084, CAT_MC),
    (0x1085, 0x1086, CAT_MN),
    (0x1087, 0x108C, CAT_MC),
    (0x108D, 0x108D, CAT_MN),
    (0x108E, 0x108E, CAT_LO),
    (0x108F, 0x108F, CAT_MC),
    (0x1090, 0x1099, CAT_ND),
    (0x109A, 0x109C, CAT_MC),
    (0x109D, 0x109D, CAT_MN),
    (0x109E, 0x109F, CAT_SO),
    (0x10A0, 0x10C5, CAT_LU),
    (0x10C7, 0x10C7, CAT_LU),
    (0x10CD, 0x10CD, CAT_LU),
    (0x10D0, 0x10FA, CAT_LL),
    (0x10FB, 0x10FB, CAT_PO),
    (0x10FC, 0x10FC, CAT_LM),
    (0x10FD, 0x10FF, CAT_LL),
    (0x1100, 0x1248, CAT_LO),
    (0x124A, 0x124D, CAT_LO),
    (0x1250, 0x1256, CAT_LO),
    (0x1258, 0x1258, CAT_LO),
    (0x125A, 0x125D, CAT_LO),
    (0x1260, 0x1288, CAT_LO),
    (0x128A, 0x128D, CAT_LO),
    (0x1290, 0x12B0, CAT_LO),
    (0x12B2, 0x12B5, CAT_LO),
    (0x12B8, 0x12BE, CAT_LO),
    (0x12C0, 0x12C0, CAT_LO),
    (0x12C2, 0x12C5, CAT_LO),
    (0x12C8, 0x12D6, CAT_LO),
    (0x12D8, 0x1310, CAT_LO),
    (0x1312, 0x1315, CAT_LO),
    (0x1318, 0x135A, CAT_LO),
    (0x135D, 0x135F, CAT_MN),
    (0x1360, 0x1368, CAT_PO),
    (0x1369, 0x137C, CAT_NO),
    (0x1380, 0x138F, CAT_LO),
    (0x1390, 0x1399, CAT_SO),
    (0x13A0, 0x13F5, CAT_LU),
    (0x13F8, 0x13FD, CAT_LL),
    (0x1400, 0x1400, CAT_PD),
    (0x1401, 0x166C, CAT_LO),
    (0x166D, 0x166D, CAT_SO),
    (0x166E, 0x166E, CAT_PO),
    (0x166F, 0x167F, CAT_LO),
    (0x1680, 0x1680, CAT_ZS),
    (0x1681, 0x169A, CAT_LO),
    (0x169B, 0x169B, CAT_PS),
    (0x169C, 0x169C, CAT_PE),
    (0x16A0, 0x16EA, CAT_LO),
    (0x16EB, 0x16ED, CAT_PO),
    (0x16EE, 0x16F0, CAT_NL),
    (0x16F1, 0x16F8, CAT_LO),
    (0x1700, 0x1711, CAT_LO),
    (0x1712, 0x1714, CAT_MN),
    (0x1715, 0x1715, CAT_MC),
    (0x171F, 0x1731, CAT_LO),
    (0x1732, 0x1733, CAT_MN),
    (0x1734, 0x1734, CAT_MC),
    (0x1735, 0x1736, CAT_PO),
    (0x1740, 0x1751, CAT_LO),
    (0x1752, 0x1753, CAT_MN),
    (0x1760, 0x176C, CAT_LO),
    (0x176E, 0x1770, CAT_LO),
    (0x1772, 0x1773, CAT_MN),
    (0x1780, 0x17B3, CAT_LO),
    (0x17B4, 0x17B5, CAT_MN),
    (0x17B6, 0x17B6, CAT_MC),
    (0x17B7, 0x17BD, CAT_MN),
    (0x17BE, 0x17C5, CAT_MC),
    (0x17C6, 0x17C6, CAT_MN),
    (0x17C7, 0x17C8, CAT_MC),
    (0x17C9, 0x17D3, CAT_MN),
    (0x17D4, 0x17D6, CAT_PO),
    (0x17D7, 0x17D7, CAT_LM),
    (0x17D8, 0x17DA, CAT_PO),
    (0x17DB, 0x17DB, CAT_SC),
    (0x17DC, 0x17DC, CAT_LO),
    (0x17DD, 0x17DD, CAT_MN),
    (0x17E0, 0x17E9, CAT_ND),
    (0x17F0, 0x17F9, CAT_NO),
    (0x1800, 0x1805, CAT_PO),
    (0x1806, 0x1806, CAT_PD),
    (0x1807, 0x180A, CAT_PO),
    (0x180B, 0x180D, CAT_MN),
    (0x180E, 0x180E, CAT_CF),
    (0x180F, 0x180F, CAT_MN),
    (0x1810, 0x1819, CAT_ND),
    (0x1820, 0x1842, CAT_LO),
    (0x1843, 0x1843, CAT_LM),
    (0x1844, 0x1878, CAT_LO),
    (0x1880, 0x1884, CAT_LO),
    (0x1885, 0x1886, CAT_MN),
    (0x1887, 0x18A8, CAT_LO),
    (0x18A9, 0x18A9, CAT_MN),
    (0x18AA, 0x18AA, CAT_LO),
    (0x18B0, 0x18F5, CAT_LO),
    (0x1900, 0x191E, CAT_LO),
    (0x1920, 0x1922, CAT_MN),
    (0x1923, 0x1926, CAT_MC),
    (0x1927, 0x1928, CAT_MN),
    (0x1929, 0x192B, CAT_MC),
    (0x1930, 0x1931, CAT_MC),
    (0x1932, 0x1932, CAT_MN),
    (0x1933, 0x1938, CAT_MC),
    (0x1939, 0x193B, CAT_MN),
    (0x1940, 0x1940, CAT_SO),
    (0x1944, 0x1945, CAT_PO),
    (0x1946, 0x194F, CAT_ND),
    (0x1950, 0x196D, CAT_LO),
    (0x1970, 0x1974, CAT_LO),
    (0x1980, 0x19AB, CAT_LO),
    (0x19B0, 0x19C9, CAT_LO),
    (0x19D0, 0x19D9, CAT_ND),
    (0x19DA, 0x19DA, CAT_NO),
    (0x19DE, 0x19FF, CAT_SO),
    (0x1A00, 0x1A16, CAT_LO),
    (0x1A17, 0x1A18, CAT_MN),
    (0x1A19, 0x1A1A, CAT_MC),
    (0x1A1B, 0x1A1B, CAT_MN),
    (0x1A1E, 0x1A1F, CAT_PO),
    (0x1A20, 0x1A54, CAT_LO),
    (0x1A55, 0x1A55, CAT_MC),
    (0x1A56, 0x1A56, CAT_MN),
    (0x1A57, 0x1A57, CAT_MC),
    (0x1A58, 0x1A5E, CAT_MN),
    (0x1A60, 0x1A60, CAT_MN),
    (0x1A61, 0x1A61, CAT_MC),
    (0x1A62, 0x1A62, CAT_MN),
    (0x1A63, 0x1A64, CAT_MC),
    (0x1A65, 0x1A6C, CAT_MN),
    (0x1A6D, 0x1A72, CAT_MC),
    (0x1A73, 0x1A7C, CAT_MN),
    (0x1A7F, 0x1A7F, CAT_MN),
    (0x1A80, 0x1A89, CAT_ND),
    (0x1A90, 0x1A99, CAT_ND),
    (0x1AA0, 0x1AA6, CAT_PO),
    (0x1AA7, 0x1AA7, CAT_LM),
    (0x1AA8, 0x1AAD, CAT_PO),
    (0x1AB0, 0x1ABD, CAT_MN),
    (0x1ABE, 0x1ABE, CAT_ME),
    (0x1ABF, 0x1AF0, CAT_MN),
    (0x1B00, 0x1B03, CAT_MN),
    (0x1B04, 0x1B04, CAT_MC),
    (0x1B05, 0x1B33, CAT_LO),
    (0x1B34, 0x1B34, CAT_MN),
    (0x1B35, 0x1B35, CAT_MC),
    (0x1B36, 0x1B3A, CAT_MN),
    (0x1B3B, 0x1B3B, CAT_MC),
    (0x1B3C, 0x1B3C, CAT_MN),
    (0x1B3D, 0x1B41, CAT_MC),
    (0x1B42, 0x1B42, CAT_MN),
    (0x1B43, 0x1B44, CAT_MC),
    (0x1B45, 0x1B4C, CAT_LO),
    (0x1B4E, 0x1B4F, CAT_PO),
    (0x1B50, 0x1B59, CAT_ND),
    (0x1B5A, 0x1B60, CAT_PO),
    (0x1B61, 0x1B6A, CAT_SO),
    (0x1B6B, 0x1B73, CAT_MN),
    (0x1B74, 0x1B7C, CAT_SO),
    (0x1B7D, 0x1B7F, CAT_PO),
    (0x1B80, 0x1B81, CAT_MN),
    (0x1B82, 0x1B82, CAT_MC),
    (0x1B83, 0x1BA0, CAT_LO),
    (0x1BA1, 0x1BA1, CAT_MC),
    (0x1BA2, 0x1BA5, CAT_MN),
    (0x1BA6, 0x1BA7, CAT_MC),
    (0x1BA8, 0x1BA9, CAT_MN),
    (0x1BAA, 0x1BAA, CAT_MC),
    (0x1BAB, 0x1BAD, CAT_MN),
    (0x1BAE, 0x1BAF, CAT_LO),
    (0x1BB0, 0x1BB9, CAT_ND),
    (0x1BBA, 0x1BE5, CAT_LO),
    (0x1BE6, 0x1BE6, CAT_MN),
    (0x1BE7, 0x1BE7, CAT_MC),
    (0x1BE8, 0x1BE9, CAT_MN),
    (0x1BEA, 0x1BEC, CAT_MC),
    (0x1BED, 0x1BED, CAT_MN),
    (0x1BEE, 0x1BEE, CAT_MC),
    (0x1BEF, 0x1BF1, CAT_MN),
    (0x1BF2, 0x1BF3, CAT_MC),
    (0x1BFC, 0x1BFF, CAT_PO),
    (0x1C00, 0x1C23, CAT_LO),
    (0x1C24, 0x1C2B, CAT_MC),
    (0x1C2C, 0x1C33, CAT_MN),
    (0x1C34, 0x1C35, CAT_MC),
    (0x1C36, 0x1C37, CAT_MN),
    (0x1C3B, 0x1C3F, CAT_PO),
    (0x1C40, 0x1C49, CAT_ND),
    (0x1C4D, 0x1C4F, CAT_LO),
    (0x1C50, 0x1C59, CAT_ND),
    (0x1C5A, 0x1C77, CAT_LO),
    (0x1C78, 0x1C7D, CAT_LM),
    (0x1C7E, 0x1C7F, CAT_PO),
    (0x1C80, 0x1C88, CAT_LL),
    (0x1C89, 0x1C89, CAT_LU),
    (0x1C8A, 0x1C8A, CAT_LL),
    (0x1C90, 0x1CBA, CAT_LU),
    (0x1CBD, 0x1CBF, CAT_LU),
    (0x1CC0, 0x1CC7, CAT_PO),
    (0x1CD0, 0x1CD2, CAT_MN),
    (0x1CD3, 0x1CD3, CAT_PO),
    (0x1CD4, 0x1CE0, CAT_MN),
    (0x1CE1, 0x1CE1, CAT_MC),
    (0x1CE2, 0x1CE8, CAT_MN),
    (0x1CE9, 0x1CEC, CAT_LO),
    (0x1CED, 0x1CED, CAT_MN),
    (0x1CEE, 0x1CF3, CAT_LO),
    (0x1CF4, 0x1CF4, CAT_MN),
    (0x1CF5, 0x1CF6, CAT_LO),
    (0x1CF7, 0x1CF7, CAT_MC),
    (0x1CF8, 0x1CF9, CAT_MN),
    (0x1CFA, 0x1CFA, CAT_LO),
    (0x1D00, 0x1D2B, CAT_LL),
    (0x1D2C, 0x1D6A, CAT_LM),
    (0x1D6B, 0x1D77, CAT_LL),
    (0x1D78, 0x1D78, CAT_LM),
    (0x1D79, 0x1D9A, CAT_LL),
    (0x1D9B, 0x1DBF, CAT_LM),
    (0x1DC0, 0x1DFF, CAT_MN),
    (0x1E00, 0x1E00, CAT_LU),
    (0x1E01, 0x1E01, CAT_LL),
    (0x1E02, 0x1E02, CAT_LU),
    (0x1E03, 0x1E03, CAT_LL),
    (0x1E04, 0x1E04, CAT_LU),
    (0x1E05, 0x1E05, CAT_LL),
    (0x1E06, 0x1E06, CAT_LU),
    (0x1E07, 0x1E07, CAT_LL),
    (0x1E08, 0x1E08, CAT_LU),
    (0x1E09, 0x1E09, CAT_LL),
    (0x1E0A, 0x1E0A, CAT_LU),
    (0x1E0B, 0x1E0B, CAT_LL),
    (0x1E0C, 0x1E0C, CAT_LU),
    (0x1E0D, 0x1E0D, CAT_LL),
    (0x1E0E, 0x1E0E, CAT_LU),
    (0x1E0F, 0x1E0F, CAT_LL),
    (0x1E10, 0x1E10, CAT_LU),
    (0x1E11, 0x1E11, CAT_LL),
    (0x1E12, 0x1E12, CAT_LU),
    (0x1E13, 0x1E13, CAT_LL),
    (0x1E14, 0x1E14, CAT_LU),
    (0x1E15, 0x1E15, CAT_LL),
    (0x1E16, 0x1E16, CAT_LU),
    (0x1E17, 0x1E17, CAT_LL),
    (0x1E18, 0x1E18, CAT_LU),
    (0x1E19, 0x1E19, CAT_LL),
    (0x1E1A, 0x1E1A, CAT_LU),
    (0x1E1B, 0x1E1B, CAT_LL),
    (0x1E1C, 0x1E1C, CAT_LU),
    (0x1E1D, 0x1E1D, CAT_LL),
    (0x1E1E, 0x1E1E, CAT_LU),
    (0x1E1F, 0x1E1F, CAT_LL),
    (0x1E20, 0x1E20, CAT_LU),
    (0x1E21, 0x1E21, CAT_LL),
    (0x1E22, 0x1E22, CAT_LU),
    (0x1E23, 0x1E23, CAT_LL),
    (0x1E24, 0x1E24, CAT_LU),
    (0x1E25, 0x1E25, CAT_LL),
    (0x1E26, 0x1E26, CAT_LU),
    (0x1E27, 0x1E27, CAT_LL),
    (0x1E28, 0x1E28, CAT_LU),
    (0x1E29, 0x1E29, CAT_LL),
    (0x1E2A, 0x1E2A, CAT_LU),
    (0x1E2B, 0x1E2B, CAT_LL),
    (0x1E2C, 0x1E2C, CAT_LU),
    (0x1E2D, 0x1E2D, CAT_LL),
    (0x1E2E, 0x1E2E, CAT_LU),
    (0x1E2F, 0x1E2F, CAT_LL),
    (0x1E30, 0x1E30, CAT_LU),
    (0x1E31, 0x1E31, CAT_LL),
    (0x1E32, 0x1E32, CAT_LU),
    (0x1E33, 0x1E33, CAT_LL),
    (0x1E34, 0x1E34, CAT_LU),
    (0x1E35, 0x1E35, CAT_LL),
    (0x1E36, 0x1E36, CAT_LU),
    (0x1E37, 0x1E37, CAT_LL),
    (0x1E38, 0x1E38, CAT_LU),
    (0x1E39, 0x1E39, CAT_LL),
    (0x1E3A, 0x1E3A, CAT_LU),
    (0x1E3B, 0x1E3B, CAT_LL),
    (0x1E3C, 0x1E3C, CAT_LU),
    (0x1E3D, 0x1E3D, CAT_LL),
    (0x1E3E, 0x1E3E, CAT_LU),
    (0x1E3F, 0x1E3F, CAT_LL),
    (0x1E40, 0x1E40, CAT_LU),
    (0x1E41, 0x1E41, CAT_LL),
    (0x1E42, 0x1E42, CAT_LU),
    (0x1E43, 0x1E43, CAT_LL),
    (0x1E44, 0x1E44, CAT_LU),
    (0x1E45, 0x1E45, CAT_LL),
    (0x1E46, 0x1E46, CAT_LU),
    (0x1E47, 0x1E47, CAT_LL),
    (0x1E48, 0x1E48, CAT_LU),
    (0x1E49, 0x1E49, CAT_LL),
    (0x1E4A, 0x1E4A, CAT_LU),
    (0x1E4B, 0x1E4B, CAT_LL),
    (0x1E4C, 0x1E4C, CAT_LU),
    (0x1E4D, 0x1E4D, CAT_LL),
    (0x1E4E, 0x1E4E, CAT_LU),
    (0x1E4F, 0x1E4F, CAT_LL),
    (0x1E50, 0x1E50, CAT_LU),
    (0x1E51, 0x1E51, CAT_LL),
    (0x1E52, 0x1E52, CAT_LU),
    (0x1E53, 0x1E53, CAT_LL),
    (0x1E54, 0x1E54, CAT_LU),
    (0x1E55, 0x1E55, CAT_LL),
    (0x1E56, 0x1E56, CAT_LU),
    (0x1E57, 0x1E57, CAT_LL),
    (0x1E58, 0x1E58, CAT_LU),
    (0x1E59, 0x1E59, CAT_LL),
    (0x1E5A, 0x1E5A, CAT_LU),
    (0x1E5B, 0x1E5B, CAT_LL),
    (0x1E5C, 0x1E5C, CAT_LU),
    (0x1E5D, 0x1E5D, CAT_LL),
    (0x1E5E, 0x1E5E, CAT_LU),
    (0x1E5F, 0x1E5F, CAT_LL),
    (0x1E60, 0x1E60, CAT_LU),
    (0x1E61, 0x1E61, CAT_LL),
    (0x1E62, 0x1E62, CAT_LU),
    (0x1E63, 0x1E63, CAT_LL),
    (0x1E64, 0x1E64, CAT_LU),
    (0x1E65, 0x1E65, CAT_LL),
    (0x1E66, 0x1E66, CAT_LU),
    (0x1E67, 0x1E67, CAT_LL),
    (0x1E68, 0x1E68, CAT_LU),
    (0x1E69, 0x1E69, CAT_LL),
    (0x1E6A, 0x1E6A, CAT_LU),
    (0x1E6B, 0x1E6B, CAT_LL),
    (0x1E6C, 0x1E6C, CAT_LU),
    (0x1E6D, 0x1E6D, CAT_LL),
    (0x1E6E, 0x1E6E, CAT_LU),
    (0x1E6F, 0x1E6F, CAT_LL),
    (0x1E70, 0x1E70, CAT_LU),
    (0x1E71, 0x1E71, CAT_LL),
    (0x1E72, 0x1E72, CAT_LU),
    (0x1E73, 0x1E73, CAT_LL),
    (0x1E74, 0x1E74, CAT_LU),
    (0x1E75, 0x1E75, CAT_LL),
    (0x1E76, 0x1E76, CAT_LU),
    (0x1E77, 0x1E77, CAT_LL),
    (0x1E78, 0x1E78, CAT_LU),
    (0x1E79, 0x1E79, CAT_LL),
    (0x1E7A, 0x1E7A, CAT_LU),
    (0x1E7B, 0x1E7B, CAT_LL),
    (0x1E7C, 0x1E7C, CAT_LU),
    (0x1E7D, 0x1E7D, CAT_LL),
    (0x1E7E, 0x1E7E, CAT_LU),
    (0x1E7F, 0x1E7F, CAT_LL),
    (0x1E80, 0x1E80, CAT_LU),
    (0x1E81, 0x1E81, CAT_LL),
    (0x1E82, 0x1E82, CAT_LU),
    (0x1E83, 0x1E83, CAT_LL),
    (0x1E84, 0x1E84, CAT_LU),
    (0x1E85, 0x1E85, CAT_LL),
    (0x1E86, 0x1E86, CAT_LU),
    (0x1E87, 0x1E87, CAT_LL),
    (0x1E88, 0x1E88, CAT_LU),
    (0x1E89, 0x1E89, CAT_LL),
    (0x1E8A, 0x1E8A, CAT_LU),
    (0x1E8B, 0x1E8B, CAT_LL),
    (0x1E8C, 0x1E8C, CAT_LU),
    (0x1E8D, 0x1E8D, CAT_LL),
    (0x1E8E, 0x1E8E, CAT_LU),
    (0x1E8F, 0x1E8F, CAT_LL),
    (0x1E90, 0x1E90, CAT_LU),
    (0x1E91, 0x1E91, CAT_LL),
    (0x1E92, 0x1E92, CAT_LU),
    (0x1E93, 0x1E93, CAT_LL),
    (0x1E94, 0x1E94, CAT_LU),
    (0x1E95, 0x1E9D, CAT_LL),
    (0x1E9E, 0x1E9E, CAT_LU),
    (0x1E9F, 0x1E9F, CAT_LL),
    (0x1EA0, 0x1EA0, CAT_LU),
    (0x1EA1, 0x1EA1, CAT_LL),
    (0x1EA2, 0x1EA2, CAT_LU),
    (0x1EA3, 0x1EA3, CAT_LL),
    (0x1EA4, 0x1EA4, CAT_LU),
    (0x1EA5, 0x1EA5, CAT_LL),
    (0x1EA6, 0x1EA6, CAT_LU),
    (0x1EA7, 0x1EA7, CAT_LL),
    (0x1EA8, 0x1EA8, CAT_LU),
    (0x1EA9, 0x1EA9, CAT_LL),
    (0x1EAA, 0x1EAA, CAT_LU),
    (0x1EAB, 0x1EAB, CAT_LL),
    (0x1EAC, 0x1EAC, CAT_LU),
    (0x1EAD, 0x1EAD, CAT_LL),
    (0x1EAE, 0x1EAE, CAT_LU),
    (0x1EAF, 0x1EAF, CAT_LL),
    (0x1EB0, 0x1EB0, CAT_LU),
    (0x1EB1, 0x1EB1, CAT_LL),
    (0x1EB2, 0x1EB2, CAT_LU),
    (0x1EB3, 0x1EB3, CAT_LL),
    (0x1EB4, 0x1EB4, CAT_LU),
    (0x1EB5, 0x1EB5, CAT_LL),
    (0x1EB6, 0x1EB6, CAT_LU),
    (0x1EB7, 0x1EB7, CAT_LL),
    (0x1EB8, 0x1EB8, CAT_LU),
    (0x1EB9, 0x1EB9, CAT_LL),
    (0x1EBA, 0x1EBA, CAT_LU),
    (0x1EBB, 0x1EBB, CAT_LL),
    (0x1EBC, 0x1EBC, CAT_LU),
    (0x1EBD, 0x1EBD, CAT_LL),
    (0x1EBE, 0x1EBE, CAT_LU),
    (0x1EBF, 0x1EBF, CAT_LL),
    (0x1EC0, 0x1EC0, CAT_LU),
    (0x1EC1, 0x1EC1, CAT_LL),
    (0x1EC2, 0x1EC2, CAT_LU),
    (0x1EC3, 0x1EC3, CAT_LL),
    (0x1EC4, 0x1EC4, CAT_LU),
    (0x1EC5, 0x1EC5, CAT_LL),
    (0x1EC6, 0x1EC6, CAT_LU),
    (0x1EC7, 0x1EC7, CAT_LL),
    (0x1EC8, 0x1EC8, CAT_LU),
    (0x1EC9, 0x1EC9, CAT_LL),
    (0x1ECA, 0x1ECA, CAT_LU),
    (0x1ECB, 0x1ECB, CAT_LL),
    (0x1ECC, 0x1ECC, CAT_LU),
    (0x1ECD, 0x1ECD, CAT_LL),
    (0x1ECE, 0x1ECE, CAT_LU),
    (0x1ECF, 0x1ECF, CAT_LL),
    (0x1ED0, 0x1ED0, CAT_LU),
    (0x1ED1, 0x1ED1, CAT_LL),
    (0x1ED2, 0x1ED2, CAT_LU),
    (0x1ED3, 0x1ED3, CAT_LL),
    (0x1ED4, 0x1ED4, CAT_LU),
    (0x1ED5, 0x1ED5, CAT_LL),
    (0x1ED6, 0x1ED6, CAT_LU),
    (0x1ED7, 0x1ED7, CAT_LL),
    (0x1ED8, 0x1ED8, CAT_LU),
    (0x1ED9, 0x1ED9, CAT_LL),
    (0x1EDA, 0x1EDA, CAT_LU),
    (0x1EDB, 0x1EDB, CAT_LL),
    (0x1EDC, 0x1EDC, CAT_LU),
    (0x1EDD, 0x1EDD, CAT_LL),
    (0x1EDE, 0x1EDE, CAT_LU),
    (0x1EDF, 0x1EDF, CAT_LL),
    (0x1EE0, 0x1EE0, CAT_LU),
    (0x1EE1, 0x1EE1, CAT_LL),
    (0x1EE2, 0x1EE2, CAT_LU),
    (0x1EE3, 0x1EE3, CAT_LL),
    (0x1EE4, 0x1EE4, CAT_LU),
    (0x1EE5, 0x1EE5, CAT_LL),
    (0x1EE6, 0x1EE6, CAT_LU),
    (0x1EE7, 0x1EE7, CAT_LL),
    (0x1EE8, 0x1EE8, CAT_LU),
    (0x1EE9, 0x1EE9, CAT_LL),
    (0x1EEA, 0x1EEA, CAT_LU),
    (0x1EEB, 0x1EEB, CAT_LL),
    (0x1EEC, 0x1EEC, CAT_LU),
    (0x1EED, 0x1EED, CAT_LL),
    (0x1EEE, 0x1EEE, CAT_LU),
    (0x1EEF, 0x1EEF, CAT_LL),
    (0x1EF0, 0x1EF0, CAT_LU),
    (0x1EF1, 0x1EF1, CAT_LL),
    (0x1EF2, 0x1EF2, CAT_LU),
    (0x1EF3, 0x1EF3, CAT_LL),
    (0x1EF4, 0x1EF4, CAT_LU),
    (0x1EF5, 0x1EF5, CAT_LL),
    (0x1EF6, 0x1EF6, CAT_LU),
    (0x1EF7, 0x1EF7, CAT_LL),
    (0x1EF8, 0x1EF8, CAT_LU),
    (0x1EF9, 0x1EF9, CAT_LL),
    (0x1EFA, 0x1EFA, CAT_LU),
    (0x1EFB, 0x1EFB, CAT_LL),
    (0x1EFC, 0x1EFC, CAT_LU),
    (0x1EFD, 0x1EFD, CAT_LL),
    (0x1EFE, 0x1EFE, CAT_LU),
    (0x1EFF, 0x1F07, CAT_LL),
    (0x1F08, 0x1F0F, CAT_LU),
    (0x1F10, 0x1F15, CAT_LL),
    (0x1F18, 0x1F1D, CAT_LU),
    (0x1F20, 0x1F27, CAT_LL),
    (0x1F28, 0x1F2F, CAT_LU),
    (0x1F30, 0x1F37, CAT_LL),
    (0x1F38, 0x1F3F, CAT_LU),
    (0x1F40, 0x1F45, CAT_LL),
    (0x1F48, 0x1F4D, CAT_LU),
    (0x1F50, 0x1F57, CAT_LL),
    (0x1F59, 0x1F59, CAT_LU),
    (0x1F5B, 0x1F5B, CAT_LU),
    (0x1F5D, 0x1F5D, CAT_LU),
    (0x1F5F, 0x1F5F, CAT_LU),
    (0x1F60, 0x1F67, CAT_LL),
    (0x1F68, 0x1F6F, CAT_LU),
    (0x1F70, 0x1F7D, CAT_LL),
    (0x1F80, 0x1F87, CAT_LL),
    (0x1F88, 0x1F8F, CAT_LT),
    (0x1F90, 0x1F97, CAT_LL),
    (0x1F98, 0x1F9F, CAT_LT),
    (0x1FA0, 0x1FA7, CAT_LL),
    (0x1FA8, 0x1FAF, CAT_LT),
    (0x1FB0, 0x1FB4, CAT_LL),
    (0x1FB6, 0x1FB7, CAT_LL),
    (0x1FB8, 0x1FBB, CAT_LU),
    (0x1FBC, 0x1FBC, CAT_LT),
    (0x1FBD, 0x1FBD, CAT_SK),
    (0x1FBE, 0x1FBE, CAT_LL),
    (0x1FBF, 0x1FC1, CAT_SK),
    (0x1FC2, 0x1FC4, CAT_LL),
    (0x1FC6, 0x1FC7, CAT_LL),
    (0x1FC8, 0x1FCB, CAT_LU),
    (0x1FCC, 0x1FCC, CAT_LT),
    (0x1FCD, 0x1FCF, CAT_SK),
    (0x1FD0, 0x1FD3, CAT_LL),
    (0x1FD6, 0x1FD7, CAT_LL),
    (0x1FD8, 0x1FDB, CAT_LU),
    (0x1FDD, 0x1FDF, CAT_SK),
    (0x1FE0, 0x1FE7, CAT_LL),
    (0x1FE8, 0x1FEC, CAT_LU),
    (0x1FED, 0x1FEF, CAT_SK),
    (0x1FF2, 0x1FF4, CAT_LL),
    (0x1FF6, 0x1FF7, CAT_LL),
    (0x1FF8, 0x1FFB, CAT_LU),
    (0x1FFC, 0x1FFC, CAT_LT),
    (0x1FFD, 0x1FFE, CAT_SK),
    (0x2000, 0x200A, CAT_ZS),
    (0x200B, 0x200F, CAT_CF),
    (0x2010, 0x2015, CAT_PD),
    (0x2016, 0x2017, CAT_PO),
    (0x2018, 0x2018, CAT_PI),
    (0x2019, 0x2019, CAT_PF),
    (0x201A, 0x201A, CAT_PS),
    (0x201B, 0x201C, CAT_PI),
    (0x201D, 0x201D, CAT_PF),
    (0x201E, 0x201E, CAT_PS),
    (0x201F, 0x201F, CAT_PI),
    (0x2020, 0x2027, CAT_PO),
    (0x2028, 0x2028, CAT_ZL),
    (0x2029, 0x2029, CAT_ZP),
    (0x202A, 0x202E, CAT_CF),
    (0x202F, 0x202F, CAT_ZS),
    (0x2030, 0x2038, CAT_PO),
    (0x2039, 0x2039, CAT_PI),
    (0x203A, 0x203A, CAT_PF),
    (0x203B, 0x203E, CAT_PO),
    (0x203F, 0x2040, CAT_PC),
    (0x2041, 0x2043, CAT_PO),
    (0x2044, 0x2044, CAT_SM),
    (0x2045, 0x2045, CAT_PS),
    (0x2046, 0x2046, CAT_PE),
    (0x2047, 0x2051, CAT_PO),
    (0x2052, 0x2052, CAT_SM),
    (0x2053, 0x2053, CAT_PO),
    (0x2054, 0x2054, CAT_PC),
    (0x2055, 0x205E, CAT_PO),
    (0x205F, 0x205F, CAT_ZS),
    (0x2060, 0x2064, CAT_CF),
    (0x2066, 0x206F, CAT_CF),
    (0x2070, 0x2070, CAT_NO),
    (0x2071, 0x2071, CAT_LM),
    (0x2074, 0x2079, CAT_NO),
    (0x207A, 0x207C, CAT_SM),
    (0x207D, 0x207D, CAT_PS),
    (0x207E, 0x207E, CAT_PE),
    (0x207F, 0x207F, CAT_LM),
    (0x2080, 0x2089, CAT_NO),
    (0x208A, 0x208C, CAT_SM),
    (0x208D, 0x208D, CAT_PS),
    (0x208E, 0x208E, CAT_PE),
    (0x208F, 0x209F, CAT_LM),
    (0x20A0, 0x20C4, CAT_SC),
    (0x20D0, 0x20DC, CAT_MN),
    (0x20DD, 0x20E0, CAT_ME),
    (0x20E1, 0x20E1, CAT_MN),
    (0x20E2, 0x20E4, CAT_ME),
    (0x20E5, 0x20F0, CAT_MN),
    (0x2100, 0x2101, CAT_SO),
    (0x2102, 0x2102, CAT_LU),
    (0x2103, 0x2106, CAT_SO),
    (0x2107, 0x2107, CAT_LU),
    (0x2108, 0x2109, CAT_SO),
    (0x210A, 0x210A, CAT_LL),
    (0x210B, 0x210D, CAT_LU),
    (0x210E, 0x210F, CAT_LL),
    (0x2110, 0x2112, CAT_LU),
    (0x2113, 0x2113, CAT_LL),
    (0x2114, 0x2114, CAT_SO),
    (0x2115, 0x2115, CAT_LU),
    (0x2116, 0x2117, CAT_SO),
    (0x2118, 0x2118, CAT_SM),
    (0x2119, 0x211D, CAT_LU),
    (0x211E, 0x2123, CAT_SO),
    (0x2124, 0x2124, CAT_LU),
    (0x2125, 0x2125, CAT_SO),
    (0x2126, 0x2126, CAT_LU),
    (0x2127, 0x2127, CAT_SO),
    (0x2128, 0x2128, CAT_LU),
    (0x2129, 0x2129, CAT_SO),
    (0x212A, 0x212D, CAT_LU),
    (0x212E, 0x212E, CAT_SO),
    (0x212F, 0x212F, CAT_LL),
    (0x2130, 0x2133, CAT_LU),
    (0x2134, 0x2134, CAT_LL),
    (0x2135, 0x2138, CAT_LO),
    (0x2139, 0x2139, CAT_LL),
    (0x213A, 0x213B, CAT_SO),
    (0x213C, 0x213D, CAT_LL),
    (0x213E, 0x213F, CAT_LU),
    (0x2140, 0x2144, CAT_SM),
    (0x2145, 0x2145, CAT_LU),
    (0x2146, 0x2149, CAT_LL),
    (0x214A, 0x214A, CAT_SO),
    (0x214B, 0x214B, CAT_SM),
    (0x214C, 0x214D, CAT_SO),
    (0x214E, 0x214E, CAT_LL),
    (0x214F, 0x214F, CAT_SO),
    (0x2150, 0x215F, CAT_NO),
    (0x2160, 0x2182, CAT_NL),
    (0x2183, 0x2183, CAT_LU),
    (0x2184, 0x2184, CAT_LL),
    (0x2185, 0x2188, CAT_NL),
    (0x2189, 0x2189, CAT_NO),
    (0x218A, 0x218B, CAT_SO),
    (0x2190, 0x2194, CAT_SM),
    (0x2195, 0x2199, CAT_SO),
    (0x219A, 0x219B, CAT_SM),
    (0x219C, 0x219F, CAT_SO),
    (0x21A0, 0x21A0, CAT_SM),
    (0x21A1, 0x21A2, CAT_SO),
    (0x21A3, 0x21A3, CAT_SM),
    (0x21A4, 0x21A5, CAT_SO),
    (0x21A6, 0x21A6, CAT_SM),
    (0x21A7, 0x21AD, CAT_SO),
    (0x21AE, 0x21AE, CAT_SM),
    (0x21AF, 0x21CD, CAT_SO),
    (0x21CE, 0x21CF, CAT_SM),
    (0x21D0, 0x21D1, CAT_SO),
    (0x21D2, 0x21D2, CAT_SM),
    (0x21D3, 0x21D3, CAT_SO),
    (0x21D4, 0x21D4, CAT_SM),
    (0x21D5, 0x21F3, CAT_SO),
    (0x21F4, 0x22FF, CAT_SM),
    (0x2300, 0x2307, CAT_SO),
    (0x2308, 0x2308, CAT_PS),
    (0x2309, 0x2309, CAT_PE),
    (0x230A, 0x230A, CAT_PS),
    (0x230B, 0x230B, CAT_PE),
    (0x230C, 0x231F, CAT_SO),
    (0x2320, 0x2321, CAT_SM),
    (0x2322, 0x2328, CAT_SO),
    (0x2329, 0x2329, CAT_PS),
    (0x232A, 0x232A, CAT_PE),
    (0x232B, 0x237B, CAT_SO),
    (0x237C, 0x237C, CAT_SM),
    (0x237D, 0x239A, CAT_SO),
    (0x239B, 0x23B3, CAT_SM),
    (0x23B4, 0x23DB, CAT_SO),
    (0x23DC, 0x23E1, CAT_SM),
    (0x23E2, 0x2429, CAT_SO),
    (0x2440, 0x244A, CAT_SO),
    (0x2460, 0x249B, CAT_NO),
    (0x249C, 0x24E9, CAT_SO),
    (0x24EA, 0x24FF, CAT_NO),
    (0x2500, 0x25B6, CAT_SO),
    (0x25B7, 0x25B7, CAT_SM),
    (0x25B8, 0x25C0, CAT_SO),
    (0x25C1, 0x25C1, CAT_SM),
    (0x25C2, 0x25F7, CAT_SO),
    (0x25F8, 0x25FF, CAT_SM),
    (0x2600, 0x266E, CAT_SO),
    (0x266F, 0x266F, CAT_SM),
    (0x2670, 0x2767, CAT_SO),
    (0x2768, 0x2768, CAT_PS),
    (0x2769, 0x2769, CAT_PE),
    (0x276A, 0x276A, CAT_PS),
    (0x276B, 0x276B, CAT_PE),
    (0x276C, 0x276C, CAT_PS),
    (0x276D, 0x276D, CAT_PE),
    (0x276E, 0x276E, CAT_PS),
    (0x276F, 0x276F, CAT_PE),
    (0x2770, 0x2770, CAT_PS),
    (0x2771, 0x2771, CAT_PE),
    (0x2772, 0x2772, CAT_PS),
    (0x2773, 0x2773, CAT_PE),
    (0x2774, 0x2774, CAT_PS),
    (0x2775, 0x2775, CAT_PE),
    (0x2776, 0x2793, CAT_NO),
    (0x2794, 0x27BF, CAT_SO),
    (0x27C0, 0x27C4, CAT_SM),
    (0x27C5, 0x27C5, CAT_PS),
    (0x27C6, 0x27C6, CAT_PE),
    (0x27C7, 0x27E5, CAT_SM),
    (0x27E6, 0x27E6, CAT_PS),
    (0x27E7, 0x27E7, CAT_PE),
    (0x27E8, 0x27E8, CAT_PS),
    (0x27E9, 0x27E9, CAT_PE),
    (0x27EA, 0x27EA, CAT_PS),
    (0x27EB, 0x27EB, CAT_PE),
    (0x27EC, 0x27EC, CAT_PS),
    (0x27ED, 0x27ED, CAT_PE),
    (0x27EE, 0x27EE, CAT_PS),
    (0x27EF, 0x27EF, CAT_PE),
    (0x27F0, 0x27FF, CAT_SM),
    (0x2800, 0x28FF, CAT_SO),
    (0x2900, 0x2982, CAT_SM),
    (0x2983, 0x2983, CAT_PS),
    (0x2984, 0x2984, CAT_PE),
    (0x2985, 0x2985, CAT_PS),
    (0x2986, 0x2986, CAT_PE),
    (0x2987, 0x2987, CAT_PS),
    (0x2988, 0x2988, CAT_PE),
    (0x2989, 0x2989, CAT_PS),
    (0x298A, 0x298A, CAT_PE),
    (0x298B, 0x298B, CAT_PS),
    (0x298C, 0x298C, CAT_PE),
    (0x298D, 0x298D, CAT_PS),
    (0x298E, 0x298E, CAT_PE),
    (0x298F, 0x298F, CAT_PS),
    (0x2990, 0x2990, CAT_PE),
    (0x2991, 0x2991, CAT_PS),
    (0x2992, 0x2992, CAT_PE),
    (0x2993, 0x2993, CAT_PS),
    (0x2994, 0x2994, CAT_PE),
    (0x2995, 0x2995, CAT_PS),
    (0x2996, 0x2996, CAT_PE),
    (0x2997, 0x2997, CAT_PS),
    (0x2998, 0x2998, CAT_PE),
    (0x2999, 0x29D7, CAT_SM),
    (0x29D8, 0x29D8, CAT_PS),
    (0x29D9, 0x29D9, CAT_PE),
    (0x29DA, 0x29DA, CAT_PS),
    (0x29DB, 0x29DB, CAT_PE),
    (0x29DC, 0x29FB, CAT_SM),
    (0x29FC, 0x29FC, CAT_PS),
    (0x29FD, 0x29FD, CAT_PE),
    (0x29FE, 0x2AFF, CAT_SM),
    (0x2B00, 0x2B2F, CAT_SO),
    (0x2B30, 0x2B44, CAT_SM),
    (0x2B45, 0x2B46, CAT_SO),
    (0x2B47, 0x2B4C, CAT_SM),
    (0x2B4D, 0x2B73, CAT_SO),
    (0x2B76, 0x2BFF, CAT_SO),
    (0x2C00, 0x2C2F, CAT_LU),
    (0x2C30, 0x2C5F, CAT_LL),
    (0x2C60, 0x2C60, CAT_LU),
    (0x2C61, 0x2C61, CAT_LL),
    (0x2C62, 0x2C64, CAT_LU),
    (0x2C65, 0x2C66, CAT_LL),
    (0x2C67, 0x2C67, CAT_LU),
    (0x2C68, 0x2C68, CAT_LL),
    (0x2C69, 0x2C69, CAT_LU),
    (0x2C6A, 0x2C6A, CAT_LL),
    (0x2C6B, 0x2C6B, CAT_LU),
    (0x2C6C, 0x2C6C, CAT_LL),
    (0x2C6D, 0x2C70, CAT_LU),
    (0x2C71, 0x2C71, CAT_LL),
    (0x2C72, 0x2C72, CAT_LU),
    (0x2C73, 0x2C74, CAT_LL),
    (0x2C75, 0x2C75, CAT_LU),
    (0x2C76, 0x2C7B, CAT_LL),
    (0x2C7C, 0x2C7D, CAT_LM),
    (0x2C7E, 0x2C80, CAT_LU),
    (0x2C81, 0x2C81, CAT_LL),
    (0x2C82, 0x2C82, CAT_LU),
    (0x2C83, 0x2C83, CAT_LL),
    (0x2C84, 0x2C84, CAT_LU),
    (0x2C85, 0x2C85, CAT_LL),
    (0x2C86, 0x2C86, CAT_LU),
    (0x2C87, 0x2C87, CAT_LL),
    (0x2C88, 0x2C88, CAT_LU),
    (0x2C89, 0x2C89, CAT_LL),
    (0x2C8A, 0x2C8A, CAT_LU),
    (0x2C8B, 0x2C8B, CAT_LL),
    (0x2C8C, 0x2C8C, CAT_LU),
    (0x2C8D, 0x2C8D, CAT_LL),
    (0x2C8E, 0x2C8E, CAT_LU),
    (0x2C8F, 0x2C8F, CAT_LL),
    (0x2C90, 0x2C90, CAT_LU),
    (0x2C91, 0x2C91, CAT_LL),
    (0x2C92, 0x2C92, CAT_LU),
    (0x2C93, 0x2C93, CAT_LL),
    (0x2C94, 0x2C94, CAT_LU),
    (0x2C95, 0x2C95, CAT_LL),
    (0x2C96, 0x2C96, CAT_LU),
    (0x2C97, 0x2C97, CAT_LL),
    (0x2C98, 0x2C98, CAT_LU),
    (0x2C99, 0x2C99, CAT_LL),
    (0x2C9A, 0x2C9A, CAT_LU),
    (0x2C9B, 0x2C9B, CAT_LL),
    (0x2C9C, 0x2C9C, CAT_LU),
    (0x2C9D, 0x2C9D, CAT_LL),
    (0x2C9E, 0x2C9E, CAT_LU),
    (0x2C9F, 0x2C9F, CAT_LL),
    (0x2CA0, 0x2CA0, CAT_LU),
    (0x2CA1, 0x2CA1, CAT_LL),
    (0x2CA2, 0x2CA2, CAT_LU),
    (0x2CA3, 0x2CA3, CAT_LL),
    (0x2CA4, 0x2CA4, CAT_LU),
    (0x2CA5, 0x2CA5, CAT_LL),
    (0x2CA6, 0x2CA6, CAT_LU),
    (0x2CA7, 0x2CA7, CAT_LL),
    (0x2CA8, 0x2CA8, CAT_LU),
    (0x2CA9, 0x2CA9, CAT_LL),
    (0x2CAA, 0x2CAA, CAT_LU),
    (0x2CAB, 0x2CAB, CAT_LL),
    (0x2CAC, 0x2CAC, CAT_LU),
    (0x2CAD, 0x2CAD, CAT_LL),
    (0x2CAE, 0x2CAE, CAT_LU),
    (0x2CAF, 0x2CAF, CAT_LL),
    (0x2CB0, 0x2CB0, CAT_LU),
    (0x2CB1, 0x2CB1, CAT_LL),
    (0x2CB2, 0x2CB2, CAT_LU),
    (0x2CB3, 0x2CB3, CAT_LL),
    (0x2CB4, 0x2CB4, CAT_LU),
    (0x2CB5, 0x2CB5, CAT_LL),
    (0x2CB6, 0x2CB6, CAT_LU),
    (0x2CB7, 0x2CB7, CAT_LL),
    (0x2CB8, 0x2CB8, CAT_LU),
    (0x2CB9, 0x2CB9, CAT_LL),
    (0x2CBA, 0x2CBA, CAT_LU),
    (0x2CBB, 0x2CBB, CAT_LL),
    (0x2CBC, 0x2CBC, CAT_LU),
    (0x2CBD, 0x2CBD, CAT_LL),
    (0x2CBE, 0x2CBE, CAT_LU),
    (0x2CBF, 0x2CBF, CAT_LL),
    (0x2CC0, 0x2CC0, CAT_LU),
    (0x2CC1, 0x2CC1, CAT_LL),
    (0x2CC2, 0x2CC2, CAT_LU),
    (0x2CC3, 0x2CC3, CAT_LL),
    (0x2CC4, 0x2CC4, CAT_LU),
    (0x2CC5, 0x2CC5, CAT_LL),
    (0x2CC6, 0x2CC6, CAT_LU),
    (0x2CC7, 0x2CC7, CAT_LL),
    (0x2CC8, 0x2CC8, CAT_LU),
    (0x2CC9, 0x2CC9, CAT_LL),
    (0x2CCA, 0x2CCA, CAT_LU),
    (0x2CCB, 0x2CCB, CAT_LL),
    (0x2CCC, 0x2CCC, CAT_LU),
    (0x2CCD, 0x2CCD, CAT_LL),
    (0x2CCE, 0x2CCE, CAT_LU),
    (0x2CCF, 0x2CCF, CAT_LL),
    (0x2CD0, 0x2CD0, CAT_LU),
    (0x2CD1, 0x2CD1, CAT_LL),
    (0x2CD2, 0x2CD2, CAT_LU),
    (0x2CD3, 0x2CD3, CAT_LL),
    (0x2CD4, 0x2CD4, CAT_LU),
    (0x2CD5, 0x2CD5, CAT_LL),
    (0x2CD6, 0x2CD6, CAT_LU),
    (0x2CD7, 0x2CD7, CAT_LL),
    (0x2CD8, 0x2CD8, CAT_LU),
    (0x2CD9, 0x2CD9, CAT_LL),
    (0x2CDA, 0x2CDA, CAT_LU),
    (0x2CDB, 0x2CDB, CAT_LL),
    (0x2CDC, 0x2CDC, CAT_LU),
    (0x2CDD, 0x2CDD, CAT_LL),
    (0x2CDE, 0x2CDE, CAT_LU),
    (0x2CDF, 0x2CDF, CAT_LL),
    (0x2CE0, 0x2CE0, CAT_LU),
    (0x2CE1, 0x2CE1, CAT_LL),
    (0x2CE2, 0x2CE2, CAT_LU),
    (0x2CE3, 0x2CE4, CAT_LL),
    (0x2CE5, 0x2CEA, CAT_SO),
    (0x2CEB, 0x2CEB, CAT_LU),
    (0x2CEC, 0x2CEC, CAT_LL),
    (0x2CED, 0x2CED, CAT_LU),
    (0x2CEE, 0x2CEE, CAT_LL),
    (0x2CEF, 0x2CF1, CAT_MN),
    (0x2CF2, 0x2CF2, CAT_LU),
    (0x2CF3, 0x2CF3, CAT_LL),
    (0x2CF9, 0x2CFC, CAT_PO),
    (0x2CFD, 0x2CFD, CAT_NO),
    (0x2CFE, 0x2CFF, CAT_PO),
    (0x2D00, 0x2D25, CAT_LL),
    (0x2D27, 0x2D27, CAT_LL),
    (0x2D2D, 0x2D2D, CAT_LL),
    (0x2D30, 0x2D67, CAT_LO),
    (0x2D6F, 0x2D6F, CAT_LM),
    (0x2D70, 0x2D70, CAT_PO),
    (0x2D7F, 0x2D7F, CAT_MN),
    (0x2D80, 0x2D96, CAT_LO),
    (0x2DA0, 0x2DA6, CAT_LO),
    (0x2DA8, 0x2DAE, CAT_LO),
    (0x2DB0, 0x2DB6, CAT_LO),
    (0x2DB8, 0x2DBE, CAT_LO),
    (0x2DC0, 0x2DC6, CAT_LO),
    (0x2DC8, 0x2DCE, CAT_LO),
    (0x2DD0, 0x2DD6, CAT_LO),
    (0x2DD8, 0x2DDE, CAT_LO),
    (0x2DE0, 0x2DFF, CAT_MN),
    (0x2E00, 0x2E01, CAT_PO),
    (0x2E02, 0x2E02, CAT_PI),
    (0x2E03, 0x2E03, CAT_PF),
    (0x2E04, 0x2E04, CAT_PI),
    (0x2E05, 0x2E05, CAT_PF),
    (0x2E06, 0x2E08, CAT_PO),
    (0x2E09, 0x2E09, CAT_PI),
    (0x2E0A, 0x2E0A, CAT_PF),
    (0x2E0B, 0x2E0B, CAT_PO),
    (0x2E0C, 0x2E0C, CAT_PI),
    (0x2E0D, 0x2E0D, CAT_PF),
    (0x2E0E, 0x2E16, CAT_PO),
    (0x2E17, 0x2E17, CAT_PD),
    (0x2E18, 0x2E19, CAT_PO),
    (0x2E1A, 0x2E1A, CAT_PD),
    (0x2E1B, 0x2E1B, CAT_PO),
    (0x2E1C, 0x2E1C, CAT_PI),
    (0x2E1D, 0x2E1D, CAT_PF),
    (0x2E1E, 0x2E1F, CAT_PO),
    (0x2E20, 0x2E20, CAT_PI),
    (0x2E21, 0x2E21, CAT_PF),
    (0x2E22, 0x2E22, CAT_PS),
    (0x2E23, 0x2E23, CAT_PE),
    (0x2E24, 0x2E24, CAT_PS),
    (0x2E25, 0x2E25, CAT_PE),
    (0x2E26, 0x2E26, CAT_PS),
    (0x2E27, 0x2E27, CAT_PE),
    (0x2E28, 0x2E28, CAT_PS),
    (0x2E29, 0x2E29, CAT_PE),
    (0x2E2A, 0x2E2E, CAT_PO),
    (0x2E2F, 0x2E2F, CAT_LM),
    (0x2E30, 0x2E39, CAT_PO),
    (0x2E3A, 0x2E3B, CAT_PD),
    (0x2E3C, 0x2E3F, CAT_PO),
    (0x2E40, 0x2E40, CAT_PD),
    (0x2E41, 0x2E41, CAT_PO),
    (0x2E42, 0x2E42, CAT_PS),
    (0x2E43, 0x2E4F, CAT_PO),
    (0x2E50, 0x2E51, CAT_SO),
    (0x2E52, 0x2E54, CAT_PO),
    (0x2E55, 0x2E55, CAT_PS),
    (0x2E56, 0x2E56, CAT_PE),
    (0x2E57, 0x2E57, CAT_PS),
    (0x2E58, 0x2E58, CAT_PE),
    (0x2E59, 0x2E59, CAT_PS),
    (0x2E5A, 0x2E5A, CAT_PE),
    (0x2E5B, 0x2E5B, CAT_PS),
    (0x2E5C, 0x2E5C, CAT_PE),
    (0x2E5D, 0x2E5D, CAT_PD),
    (0x2E60, 0x2E61, CAT_PO),
    (0x2E62, 0x2E62, CAT_PS),
    (0x2E63, 0x2E63, CAT_PE),
    (0x2E80, 0x2E99, CAT_SO),
    (0x2E9B, 0x2EF3, CAT_SO),
    (0x2F00, 0x2FD5, CAT_SO),
    (0x2FF0, 0x2FFF, CAT_SO),
    (0x3000, 0x3000, CAT_ZS),
    (0x3001, 0x3003, CAT_PO),
    (0x3004, 0x3004, CAT_SO),
    (0x3005, 0x3005, CAT_LM),
    (0x3006, 0x3006, CAT_LO),
    (0x3007, 0x3007, CAT_NL),
    (0x3008, 0x3008, CAT_PS),
    (0x3009, 0x3009, CAT_PE),
    (0x300A, 0x300A, CAT_PS),
    (0x300B, 0x300B, CAT_PE),
    (0x300C, 0x300C, CAT_PS),
    (0x300D, 0x300D, CAT_PE),
    (0x300E, 0x300E, CAT_PS),
    (0x300F, 0x300F, CAT_PE),
    (0x3010, 0x3010, CAT_PS),
    (0x3011, 0x3011, CAT_PE),
    (0x3012, 0x3013, CAT_SO),
    (0x3014, 0x3014, CAT_PS),
    (0x3015, 0x3015, CAT_PE),
    (0x3016, 0x3016, CAT_PS),
    (0x3017, 0x3017, CAT_PE),
    (0x3018, 0x3018, CAT_PS),
    (0x3019, 0x3019, CAT_PE),
    (0x301A, 0x301A, CAT_PS),
    (0x301B, 0x301B, CAT_PE),
    (0x301C, 0x301C, CAT_PD),
    (0x301D, 0x301D, CAT_PS),
    (0x301E, 0x301F, CAT_PE),
    (0x3020, 0x3020, CAT_SO),
    (0x3021, 0x3029, CAT_NL),
    (0x302A, 0x302D, CAT_MN),
    (0x302E, 0x302F, CAT_MC),
    (0x3030, 0x3030, CAT_PD),
    (0x3031, 0x3035, CAT_LM),
    (0x3036, 0x3037, CAT_SO),
    (0x3038, 0x303A, CAT_NL),
    (0x303B, 0x303B, CAT_LM),
    (0x303C, 0x303C, CAT_LO),
    (0x303D, 0x303D, CAT_PO),
    (0x303E, 0x303F, CAT_SO),
    (0x3041, 0x3096, CAT_LO),
    (0x3099, 0x309A, CAT_MN),
    (0x309B, 0x309C, CAT_SK),
    (0x309D, 0x309E, CAT_LM),
    (0x309F, 0x309F, CAT_LO),
    (0x30A0, 0x30A0, CAT_PD),
    (0x30A1, 0x30FA, CAT_LO),
    (0x30FB, 0x30FB, CAT_PO),
    (0x30FC, 0x30FE, CAT_LM),
    (0x30FF, 0x30FF, CAT_LO),
    (0x3105, 0x312F, CAT_LO),
    (0x3131, 0x318E, CAT_LO),
    (0x3190, 0x3191, CAT_SO),
    (0x3192, 0x3195, CAT_NO),
    (0x3196, 0x319F, CAT_SO),
    (0x31A0, 0x31BF, CAT_LO),
    (0x31C0, 0x31E5, CAT_SO),
    (0x31EF, 0x31EF, CAT_SO),
    (0x31F0, 0x31FF, CAT_LO),
    (0x3200, 0x321E, CAT_SO),
    (0x3220, 0x3229, CAT_NO),
    (0x322A, 0x3247, CAT_SO),
    (0x3248, 0x324F, CAT_NO),
    (0x3250, 0x3250, CAT_SO),
    (0x3251, 0x325F, CAT_NO),
    (0x3260, 0x327F, CAT_SO),
    (0x3280, 0x3289, CAT_NO),
    (0x328A, 0x32B0, CAT_SO),
    (0x32B1, 0x32BF, CAT_NO),
    (0x32C0, 0x33FF, CAT_SO),
    (0x3400, 0x4DBF, CAT_LO),
    (0x4DC0, 0x4DFF, CAT_SO),
    (0x4E00, 0xA014, CAT_LO),
    (0xA015, 0xA015, CAT_LM),
    (0xA016, 0xA48C, CAT_LO),
    (0xA490, 0xA4C6, CAT_SO),
    (0xA4D0, 0xA4F7, CAT_LO),
    (0xA4F8, 0xA4FD, CAT_LM),
    (0xA4FE, 0xA4FF, CAT_PO),
    (0xA500, 0xA60B, CAT_LO),
    (0xA60C, 0xA60C, CAT_LM),
    (0xA60D, 0xA60F, CAT_PO),
    (0xA610, 0xA61F, CAT_LO),
    (0xA620, 0xA629, CAT_ND),
    (0xA62A, 0xA62B, CAT_LO),
    (0xA640, 0xA640, CAT_LU),
    (0xA641, 0xA641, CAT_LL),
    (0xA642, 0xA642, CAT_LU),
    (0xA643, 0xA643, CAT_LL),
    (0xA644, 0xA644, CAT_LU),
    (0xA645, 0xA645, CAT_LL),
    (0xA646, 0xA646, CAT_LU),
    (0xA647, 0xA647, CAT_LL),
    (0xA648, 0xA648, CAT_LU),
    (0xA649, 0xA649, CAT_LL),
    (0xA64A, 0xA64A, CAT_LU),
    (0xA64B, 0xA64B, CAT_LL),
    (0xA64C, 0xA64C, CAT_LU),
    (0xA64D, 0xA64D, CAT_LL),
    (0xA64E, 0xA64E, CAT_LU),
    (0xA64F, 0xA64F, CAT_LL),
    (0xA650, 0xA650, CAT_LU),
    (0xA651, 0xA651, CAT_LL),
    (0xA652, 0xA652, CAT_LU),
    (0xA653, 0xA653, CAT_LL),
    (0xA654, 0xA654, CAT_LU),
    (0xA655, 0xA655, CAT_LL),
    (0xA656, 0xA656, CAT_LU),
    (0xA657, 0xA657, CAT_LL),
    (0xA658, 0xA658, CAT_LU),
    (0xA659, 0xA659, CAT_LL),
    (0xA65A, 0xA65A, CAT_LU),
    (0xA65B, 0xA65B, CAT_LL),
    (0xA65C, 0xA65C, CAT_LU),
    (0xA65D, 0xA65D, CAT_LL),
    (0xA65E, 0xA65E, CAT_LU),
    (0xA65F, 0xA65F, CAT_LL),
    (0xA660, 0xA660, CAT_LU),
    (0xA661, 0xA661, CAT_LL),
    (0xA662, 0xA662, CAT_LU),
    (0xA663, 0xA663, CAT_LL),
    (0xA664, 0xA664, CAT_LU),
    (0xA665, 0xA665, CAT_LL),
    (0xA666, 0xA666, CAT_LU),
    (0xA667, 0xA667, CAT_LL),
    (0xA668, 0xA668, CAT_LU),
    (0xA669, 0xA669, CAT_LL),
    (0xA66A, 0xA66A, CAT_LU),
    (0xA66B, 0xA66B, CAT_LL),
    (0xA66C, 0xA66C, CAT_LU),
    (0xA66D, 0xA66D, CAT_LL),
    (0xA66E, 0xA66E, CAT_LO),
    (0xA66F, 0xA66F, CAT_MN),
    (0xA670, 0xA672, CAT_ME),
    (0xA673, 0xA673, CAT_PO),
    (0xA674, 0xA67D, CAT_MN),
    (0xA67E, 0xA67E, CAT_PO),
    (0xA67F, 0xA67F, CAT_LM),
    (0xA680, 0xA680, CAT_LU),
    (0xA681, 0xA681, CAT_LL),
    (0xA682, 0xA682, CAT_LU),
    (0xA683, 0xA683, CAT_LL),
    (0xA684, 0xA684, CAT_LU),
    (0xA685, 0xA685, CAT_LL),
    (0xA686, 0xA686, CAT_LU),
    (0xA687, 0xA687, CAT_LL),
    (0xA688, 0xA688, CAT_LU),
    (0xA689, 0xA689, CAT_LL),
    (0xA68A, 0xA68A, CAT_LU),
    (0xA68B, 0xA68B, CAT_LL),
    (0xA68C, 0xA68C, CAT_LU),
    (0xA68D, 0xA68D, CAT_LL),
    (0xA68E, 0xA68E, CAT_LU),
    (0xA68F, 0xA68F, CAT_LL),
    (0xA690, 0xA690, CAT_LU),
    (0xA691, 0xA691, CAT_LL),
    (0xA692, 0xA692, CAT_LU),
    (0xA693, 0xA693, CAT_LL),
    (0xA694, 0xA694, CAT_LU),
    (0xA695, 0xA695, CAT_LL),
    (0xA696, 0xA696, CAT_LU),
    (0xA697, 0xA697, CAT_LL),
    (0xA698, 0xA698, CAT_LU),
    (0xA699, 0xA699, CAT_LL),
    (0xA69A, 0xA69A, CAT_LU),
    (0xA69B, 0xA69B, CAT_LL),
    (0xA69C, 0xA69D, CAT_LM),
    (0xA69E, 0xA69F, CAT_MN),
    (0xA6A0, 0xA6E5, CAT_LO),
    (0xA6E6, 0xA6EF, CAT_NL),
    (0xA6F0, 0xA6F1, CAT_MN),
    (0xA6F2, 0xA6F7, CAT_PO),
    (0xA700, 0xA716, CAT_SK),
    (0xA717, 0xA71F, CAT_LM),
    (0xA720, 0xA721, CAT_SK),
    (0xA722, 0xA722, CAT_LU),
    (0xA723, 0xA723, CAT_LL),
    (0xA724, 0xA724, CAT_LU),
    (0xA725, 0xA725, CAT_LL),
    (0xA726, 0xA726, CAT_LU),
    (0xA727, 0xA727, CAT_LL),
    (0xA728, 0xA728, CAT_LU),
    (0xA729, 0xA729, CAT_LL),
    (0xA72A, 0xA72A, CAT_LU),
    (0xA72B, 0xA72B, CAT_LL),
    (0xA72C, 0xA72C, CAT_LU),
    (0xA72D, 0xA72D, CAT_LL),
    (0xA72E, 0xA72E, CAT_LU),
    (0xA72F, 0xA731, CAT_LL),
    (0xA732, 0xA732, CAT_LU),
    (0xA733, 0xA733, CAT_LL),
    (0xA734, 0xA734, CAT_LU),
    (0xA735, 0xA735, CAT_LL),
    (0xA736, 0xA736, CAT_LU),
    (0xA737, 0xA737, CAT_LL),
    (0xA738, 0xA738, CAT_LU),
    (0xA739, 0xA739, CAT_LL),
    (0xA73A, 0xA73A, CAT_LU),
    (0xA73B, 0xA73B, CAT_LL),
    (0xA73C, 0xA73C, CAT_LU),
    (0xA73D, 0xA73D, CAT_LL),
    (0xA73E, 0xA73E, CAT_LU),
    (0xA73F, 0xA73F, CAT_LL),
    (0xA740, 0xA740, CAT_LU),
    (0xA741, 0xA741, CAT_LL),
    (0xA742, 0xA742, CAT_LU),
    (0xA743, 0xA743, CAT_LL),
    (0xA744, 0xA744, CAT_LU),
    (0xA745, 0xA745, CAT_LL),
    (0xA746, 0xA746, CAT_LU),
    (0xA747, 0xA747, CAT_LL),
    (0xA748, 0xA748, CAT_LU),
    (0xA749, 0xA749, CAT_LL),
    (0xA74A, 0xA74A, CAT_LU),
    (0xA74B, 0xA74B, CAT_LL),
    (0xA74C, 0xA74C, CAT_LU),
    (0xA74D, 0xA74D, CAT_LL),
    (0xA74E, 0xA74E, CAT_LU),
    (0xA74F, 0xA74F, CAT_LL),
    (0xA750, 0xA750, CAT_LU),
    (0xA751, 0xA751, CAT_LL),
    (0xA752, 0xA752, CAT_LU),
    (0xA753, 0xA753, CAT_LL),
    (0xA754, 0xA754, CAT_LU),
    (0xA755, 0xA755, CAT_LL),
    (0xA756, 0xA756, CAT_LU),
    (0xA757, 0xA757, CAT_LL),
    (0xA758, 0xA758, CAT_LU),
    (0xA759, 0xA759, CAT_LL),
    (0xA75A, 0xA75A, CAT_LU),
    (0xA75B, 0xA75B, CAT_LL),
    (0xA75C, 0xA75C, CAT_LU),
    (0xA75D, 0xA75D, CAT_LL),
    (0xA75E, 0xA75E, CAT_LU),
    (0xA75F, 0xA75F, CAT_LL),
    (0xA760, 0xA760, CAT_LU),
    (0xA761, 0xA761, CAT_LL),
    (0xA762, 0xA762, CAT_LU),
    (0xA763, 0xA763, CAT_LL),
    (0xA764, 0xA764, CAT_LU),
    (0xA765, 0xA765, CAT_LL),
    (0xA766, 0xA766, CAT_LU),
    (0xA767, 0xA767, CAT_LL),
    (0xA768, 0xA768, CAT_LU),
    (0xA769, 0xA769, CAT_LL),
    (0xA76A, 0xA76A, CAT_LU),
    (0xA76B, 0xA76B, CAT_LL),
    (0xA76C, 0xA76C, CAT_LU),
    (0xA76D, 0xA76D, CAT_LL),
    (0xA76E, 0xA76E, CAT_LU),
    (0xA76F, 0xA76F, CAT_LL),
    (0xA770, 0xA770, CAT_LM),
    (0xA771, 0xA778, CAT_LL),
    (0xA779, 0xA779, CAT_LU),
    (0xA77A, 0xA77A, CAT_LL),
    (0xA77B, 0xA77B, CAT_LU),
    (0xA77C, 0xA77C, CAT_LL),
    (0xA77D, 0xA77E, CAT_LU),
    (0xA77F, 0xA77F, CAT_LL),
    (0xA780, 0xA780, CAT_LU),
    (0xA781, 0xA781, CAT_LL),
    (0xA782, 0xA782, CAT_LU),
    (0xA783, 0xA783, CAT_LL),
    (0xA784, 0xA784, CAT_LU),
    (0xA785, 0xA785, CAT_LL),
    (0xA786, 0xA786, CAT_LU),
    (0xA787, 0xA787, CAT_LL),
    (0xA788, 0xA788, CAT_LM),
    (0xA789, 0xA78A, CAT_SK),
    (0xA78B, 0xA78B, CAT_LU),
    (0xA78C, 0xA78C, CAT_LL),
    (0xA78D, 0xA78D, CAT_LU),
    (0xA78E, 0xA78E, CAT_LL),
    (0xA78F, 0xA78F, CAT_LO),
    (0xA790, 0xA790, CAT_LU),
    (0xA791, 0xA791, CAT_LL),
    (0xA792, 0xA792, CAT_LU),
    (0xA793, 0xA795, CAT_LL),
    (0xA796, 0xA796, CAT_LU),
    (0xA797, 0xA797, CAT_LL),
    (0xA798, 0xA798, CAT_LU),
    (0xA799, 0xA799, CAT_LL),
    (0xA79A, 0xA79A, CAT_LU),
    (0xA79B, 0xA79B, CAT_LL),
    (0xA79C, 0xA79C, CAT_LU),
    (0xA79D, 0xA79D, CAT_LL),
    (0xA79E, 0xA79E, CAT_LU),
    (0xA79F, 0xA79F, CAT_LL),
    (0xA7A0, 0xA7A0, CAT_LU),
    (0xA7A1, 0xA7A1, CAT_LL),
    (0xA7A2, 0xA7A2, CAT_LU),
    (0xA7A3, 0xA7A3, CAT_LL),
    (0xA7A4, 0xA7A4, CAT_LU),
    (0xA7A5, 0xA7A5, CAT_LL),
    (0xA7A6, 0xA7A6, CAT_LU),
    (0xA7A7, 0xA7A7, CAT_LL),
    (0xA7A8, 0xA7A8, CAT_LU),
    (0xA7A9, 0xA7A9, CAT_LL),
    (0xA7AA, 0xA7AE, CAT_LU),
    (0xA7AF, 0xA7AF, CAT_LL),
    (0xA7B0, 0xA7B4, CAT_LU),
    (0xA7B5, 0xA7B5, CAT_LL),
    (0xA7B6, 0xA7B6, CAT_LU),
    (0xA7B7, 0xA7B7, CAT_LL),
    (0xA7B8, 0xA7B8, CAT_LU),
    (0xA7B9, 0xA7B9, CAT_LL),
    (0xA7BA, 0xA7BA, CAT_LU),
    (0xA7BB, 0xA7BB, CAT_LL),
    (0xA7BC, 0xA7BC, CAT_LU),
    (0xA7BD, 0xA7BD, CAT_LL),
    (0xA7BE, 0xA7BE, CAT_LU),
    (0xA7BF, 0xA7BF, CAT_LL),
    (0xA7C0, 0xA7C0, CAT_LU),
    (0xA7C1, 0xA7C1, CAT_LL),
    (0xA7C2, 0xA7C2, CAT_LU),
    (0xA7C3, 0xA7C3, CAT_LL),
    (0xA7C4, 0xA7C7, CAT_LU),
    (0xA7C8, 0xA7C8, CAT_LL),
    (0xA7C9, 0xA7C9, CAT_LU),
    (0xA7CA, 0xA7CA, CAT_LL),
    (0xA7CB, 0xA7CC, CAT_LU),
    (0xA7CD, 0xA7CD, CAT_LL),
    (0xA7CE, 0xA7CE, CAT_LU),
    (0xA7CF, 0xA7CF, CAT_LL),
    (0xA7D0, 0xA7D0, CAT_LU),
    (0xA7D1, 0xA7D1, CAT_LL),
    (0xA7D2, 0xA7D2, CAT_LU),
    (0xA7D3, 0xA7D3, CAT_LL),
    (0xA7D4, 0xA7D4, CAT_LU),
    (0xA7D5, 0xA7D5, CAT_LL),
    (0xA7D6, 0xA7D6, CAT_LU),
    (0xA7D7, 0xA7D7, CAT_LL),
    (0xA7D8, 0xA7D8, CAT_LU),
    (0xA7D9, 0xA7D9, CAT_LL),
    (0xA7DA, 0xA7DA, CAT_LU),
    (0xA7DB, 0xA7DB, CAT_LL),
    (0xA7DC, 0xA7DD, CAT_LU),
    (0xA7E2, 0xA7E2, CAT_LU),
    (0xA7F1, 0xA7F4, CAT_LM),
    (0xA7F5, 0xA7F5, CAT_LU),
    (0xA7F6, 0xA7F6, CAT_LL),
    (0xA7F7, 0xA7F7, CAT_LO),
    (0xA7F8, 0xA7F9, CAT_LM),
    (0xA7FA, 0xA7FA, CAT_LL),
    (0xA7FB, 0xA801, CAT_LO),
    (0xA802, 0xA802, CAT_MN),
    (0xA803, 0xA805, CAT_LO),
    (0xA806, 0xA806, CAT_MN),
    (0xA807, 0xA80A, CAT_LO),
    (0xA80B, 0xA80B, CAT_MN),
    (0xA80C, 0xA822, CAT_LO),
    (0xA823, 0xA824, CAT_MC),
    (0xA825, 0xA826, CAT_MN),
    (0xA827, 0xA827, CAT_MC),
    (0xA828, 0xA82B, CAT_SO),
    (0xA82C, 0xA82C, CAT_MN),
    (0xA830, 0xA835, CAT_NO),
    (0xA836, 0xA837, CAT_SO),
    (0xA838, 0xA838, CAT_SC),
    (0xA839, 0xA839, CAT_SO),
    (0xA840, 0xA873, CAT_LO),
    (0xA874, 0xA877, CAT_PO),
    (0xA880, 0xA881, CAT_MC),
    (0xA882, 0xA8B3, CAT_LO),
    (0xA8B4, 0xA8C3, CAT_MC),
    (0xA8C4, 0xA8C5, CAT_MN),
    (0xA8CE, 0xA8CF, CAT_PO),
    (0xA8D0, 0xA8D9, CAT_ND),
    (0xA8E0, 0xA8F1, CAT_MN),
    (0xA8F2, 0xA8F7, CAT_LO),
    (0xA8F8, 0xA8FA, CAT_PO),
    (0xA8FB, 0xA8FB, CAT_LO),
    (0xA8FC, 0xA8FC, CAT_PO),
    (0xA8FD, 0xA8FE, CAT_LO),
    (0xA8FF, 0xA8FF, CAT_MN),
    (0xA900, 0xA909, CAT_ND),
    (0xA90A, 0xA925, CAT_LO),
    (0xA926, 0xA92D, CAT_MN),
    (0xA92E, 0xA92F, CAT_PO),
    (0xA930, 0xA946, CAT_LO),
    (0xA947, 0xA951, CAT_MN),
    (0xA952, 0xA953, CAT_MC),
    (0xA95F, 0xA95F, CAT_PO),
    (0xA960, 0xA97C, CAT_LO),
    (0xA980, 0xA982, CAT_MN),
    (0xA983, 0xA983, CAT_MC),
    (0xA984, 0xA9B2, CAT_LO),
    (0xA9B3, 0xA9B3, CAT_MN),
    (0xA9B4, 0xA9B5, CAT_MC),
    (0xA9B6, 0xA9B9, CAT_MN),
    (0xA9BA, 0xA9BB, CAT_MC),
    (0xA9BC, 0xA9BD, CAT_MN),
    (0xA9BE, 0xA9C0, CAT_MC),
    (0xA9C1, 0xA9CD, CAT_PO),
    (0xA9CF, 0xA9CF, CAT_LM),
    (0xA9D0, 0xA9D9, CAT_ND),
    (0xA9DE, 0xA9DF, CAT_PO),
    (0xA9E0, 0xA9E4, CAT_LO),
    (0xA9E5, 0xA9E5, CAT_MN),
    (0xA9E6, 0xA9E6, CAT_LM),
    (0xA9E7, 0xA9EF, CAT_LO),
    (0xA9F0, 0xA9F9, CAT_ND),
    (0xA9FA, 0xA9FE, CAT_LO),
    (0xAA00, 0xAA28, CAT_LO),
    (0xAA29, 0xAA2E, CAT_MN),
    (0xAA2F, 0xAA30, CAT_MC),
    (0xAA31, 0xAA32, CAT_MN),
    (0xAA33, 0xAA34, CAT_MC),
    (0xAA35, 0xAA36, CAT_MN),
    (0xAA40, 0xAA42, CAT_LO),
    (0xAA43, 0xAA43, CAT_MN),
    (0xAA44, 0xAA4B, CAT_LO),
    (0xAA4C, 0xAA4C, CAT_MN),
    (0xAA4D, 0xAA4D, CAT_MC),
    (0xAA50, 0xAA59, CAT_ND),
    (0xAA5C, 0xAA5F, CAT_PO),
    (0xAA60, 0xAA6F, CAT_LO),
    (0xAA70, 0xAA70, CAT_LM),
    (0xAA71, 0xAA76, CAT_LO),
    (0xAA77, 0xAA79, CAT_SO),
    (0xAA7A, 0xAA7A, CAT_LO),
    (0xAA7B, 0xAA7B, CAT_MC),
    (0xAA7C, 0xAA7C, CAT_MN),
    (0xAA7D, 0xAA7D, CAT_MC),
    (0xAA7E, 0xAAAF, CAT_LO),
    (0xAAB0, 0xAAB0, CAT_MN),
    (0xAAB1, 0xAAB1, CAT_LO),
    (0xAAB2, 0xAAB4, CAT_MN),
    (0xAAB5, 0xAAB6, CAT_LO),
    (0xAAB7, 0xAAB8, CAT_MN),
    (0xAAB9, 0xAABD, CAT_LO),
    (0xAABE, 0xAABF, CAT_MN),
    (0xAAC0, 0xAAC0, CAT_LO),
    (0xAAC1, 0xAAC1, CAT_MN),
    (0xAAC2, 0xAAC2, CAT_LO),
    (0xAADB, 0xAADC, CAT_LO),
    (0xAADD, 0xAADD, CAT_LM),
    (0xAADE, 0xAADF, CAT_PO),
    (0xAAE0, 0xAAEA, CAT_LO),
    (0xAAEB, 0xAAEB, CAT_MC),
    (0xAAEC, 0xAAED, CAT_MN),
    (0xAAEE, 0xAAEF, CAT_MC),
    (0xAAF0, 0xAAF1, CAT_PO),
    (0xAAF2, 0xAAF2, CAT_LO),
    (0xAAF3, 0xAAF4, CAT_LM),
    (0xAAF5, 0xAAF5, CAT_MC),
    (0xAAF6, 0xAAF6, CAT_MN),
    (0xAB01, 0xAB06, CAT_LO),
    (0xAB09, 0xAB0E, CAT_LO),
    (0xAB11, 0xAB16, CAT_LO),
    (0xAB20, 0xAB26, CAT_LO),
    (0xAB28, 0xAB2E, CAT_LO),
    (0xAB30, 0xAB5A, CAT_LL),
    (0xAB5B, 0xAB5B, CAT_SK),
    (0xAB5C, 0xAB5F, CAT_LM),
    (0xAB60, 0xAB68, CAT_LL),
    (0xAB69, 0xAB69, CAT_LM),
    (0xAB6A, 0xAB6B, CAT_SK),
    (0xAB6C, 0xAB6D, CAT_LU),
    (0xAB70, 0xABBF, CAT_LL),
    (0xABC0, 0xABE2, CAT_LO),
    (0xABE3, 0xABE4, CAT_MC),
    (0xABE5, 0xABE5, CAT_MN),
    (0xABE6, 0xABE7, CAT_MC),
    (0xABE8, 0xABE8, CAT_MN),
    (0xABE9, 0xABEA, CAT_MC),
    (0xABEB, 0xABEB, CAT_PO),
    (0xABEC, 0xABEC, CAT_MC),
    (0xABED, 0xABED, CAT_MN),
    (0xABF0, 0xABF9, CAT_ND),
    (0xAC00, 0xD7A3, CAT_LO),
    (0xD7B0, 0xD7C6, CAT_LO),
    (0xD7CB, 0xD7FB, CAT_LO),
    (0xF900, 0xFA6D, CAT_LO),
    (0xFA70, 0xFAD9, CAT_LO),
    (0xFB00, 0xFB06, CAT_LL),
    (0xFB13, 0xFB17, CAT_LL),
    (0xFB1D, 0xFB1D, CAT_LO),
    (0xFB1E, 0xFB1E, CAT_MN),
    (0xFB1F, 0xFB28, CAT_LO),
    (0xFB29, 0xFB29, CAT_SM),
    (0xFB2A, 0xFB36, CAT_LO),
    (0xFB38, 0xFB3C, CAT_LO),
    (0xFB3E, 0xFB3E, CAT_LO),
    (0xFB40, 0xFB41, CAT_LO),
    (0xFB43, 0xFB44, CAT_LO),
    (0xFB46, 0xFBB1, CAT_LO),
    (0xFBB2, 0xFBC2, CAT_SK),
    (0xFBC3, 0xFBD2, CAT_SO),
    (0xFBD3, 0xFD3D, CAT_LO),
    (0xFD3E, 0xFD3E, CAT_PE),
    (0xFD3F, 0xFD3F, CAT_PS),
    (0xFD40, 0xFD4F, CAT_SO),
    (0xFD50, 0xFD8F, CAT_LO),
    (0xFD90, 0xFD91, CAT_SO),
    (0xFD92, 0xFDC7, CAT_LO),
    (0xFDC8, 0xFDCF, CAT_SO),
    (0xFDF0, 0xFDFB, CAT_LO),
    (0xFDFC, 0xFDFC, CAT_SC),
    (0xFDFD, 0xFDFF, CAT_SO),
    (0xFE00, 0xFE0F, CAT_MN),
    (0xFE10, 0xFE16, CAT_PO),
    (0xFE17, 0xFE17, CAT_PS),
    (0xFE18, 0xFE18, CAT_PE),
    (0xFE19, 0xFE19, CAT_PO),
    (0xFE20, 0xFE2F, CAT_MN),
    (0xFE30, 0xFE30, CAT_PO),
    (0xFE31, 0xFE32, CAT_PD),
    (0xFE33, 0xFE34, CAT_PC),
    (0xFE35, 0xFE35, CAT_PS),
    (0xFE36, 0xFE36, CAT_PE),
    (0xFE37, 0xFE37, CAT_PS),
    (0xFE38, 0xFE38, CAT_PE),
    (0xFE39, 0xFE39, CAT_PS),
    (0xFE3A, 0xFE3A, CAT_PE),
    (0xFE3B, 0xFE3B, CAT_PS),
    (0xFE3C, 0xFE3C, CAT_PE),
    (0xFE3D, 0xFE3D, CAT_PS),
    (0xFE3E, 0xFE3E, CAT_PE),
    (0xFE3F, 0xFE3F, CAT_PS),
    (0xFE40, 0xFE40, CAT_PE),
    (0xFE41, 0xFE41, CAT_PS),
    (0xFE42, 0xFE42, CAT_PE),
    (0xFE43, 0xFE43, CAT_PS),
    (0xFE44, 0xFE44, CAT_PE),
    (0xFE45, 0xFE46, CAT_PO),
    (0xFE47, 0xFE47, CAT_PS),
    (0xFE48, 0xFE48, CAT_PE),
    (0xFE49, 0xFE4C, CAT_PO),
    (0xFE4D, 0xFE4F, CAT_PC),
    (0xFE50, 0xFE52, CAT_PO),
    (0xFE54, 0xFE57, CAT_PO),
    (0xFE58, 0xFE58, CAT_PD),
    (0xFE59, 0xFE59, CAT_PS),
    (0xFE5A, 0xFE5A, CAT_PE),
    (0xFE5B, 0xFE5B, CAT_PS),
    (0xFE5C, 0xFE5C, CAT_PE),
    (0xFE5D, 0xFE5D, CAT_PS),
    (0xFE5E, 0xFE5E, CAT_PE),
    (0xFE5F, 0xFE61, CAT_PO),
    (0xFE62, 0xFE62, CAT_SM),
    (0xFE63, 0xFE63, CAT_PD),
    (0xFE64, 0xFE66, CAT_SM),
    (0xFE68, 0xFE68, CAT_PO),
    (0xFE69, 0xFE69, CAT_SC),
    (0xFE6A, 0xFE6B, CAT_PO),
    (0xFE70, 0xFE74, CAT_LO),
    (0xFE76, 0xFEFC, CAT_LO),
    (0xFEFF, 0xFEFF, CAT_CF),
    (0xFF01, 0xFF03, CAT_PO),
    (0xFF04, 0xFF04, CAT_SC),
    (0xFF05, 0xFF07, CAT_PO),
    (0xFF08, 0xFF08, CAT_PS),
    (0xFF09, 0xFF09, CAT_PE),
    (0xFF0A, 0xFF0A, CAT_PO),
    (0xFF0B, 0xFF0B, CAT_SM),
    (0xFF0C, 0xFF0C, CAT_PO),
    (0xFF0D, 0xFF0D, CAT_PD),
    (0xFF0E, 0xFF0F, CAT_PO),
    (0xFF10, 0xFF19, CAT_ND),
    (0xFF1A, 0xFF1B, CAT_PO),
    (0xFF1C, 0xFF1E, CAT_SM),
    (0xFF1F, 0xFF20, CAT_PO),
    (0xFF21, 0xFF3A, CAT_LU),
    (0xFF3B, 0xFF3B, CAT_PS),
    (0xFF3C, 0xFF3C, CAT_PO),
    (0xFF3D, 0xFF3D, CAT_PE),
    (0xFF3E, 0xFF3E, CAT_SK),
    (0xFF3F, 0xFF3F, CAT_PC),
    (0xFF40, 0xFF40, CAT_SK),
    (0xFF41, 0xFF5A, CAT_LL),
    (0xFF5B, 0xFF5B, CAT_PS),
    (0xFF5C, 0xFF5C, CAT_SM),
    (0xFF5D, 0xFF5D, CAT_PE),
    (0xFF5E, 0xFF5E, CAT_SM),
    (0xFF5F, 0xFF5F, CAT_PS),
    (0xFF60, 0xFF60, CAT_PE),
    (0xFF61, 0xFF61, CAT_PO),
    (0xFF62, 0xFF62, CAT_PS),
    (0xFF63, 0xFF63, CAT_PE),
    (0xFF64, 0xFF65, CAT_PO),
    (0xFF66, 0xFF6F, CAT_LO),
    (0xFF70, 0xFF70, CAT_LM),
    (0xFF71, 0xFF9D, CAT_LO),
    (0xFF9E, 0xFF9F, CAT_LM),
    (0xFFA0, 0xFFBE, CAT_LO),
    (0xFFC2, 0xFFC7, CAT_LO),
    (0xFFCA, 0xFFCF, CAT_LO),
    (0xFFD2, 0xFFD7, CAT_LO),
    (0xFFDA, 0xFFDC, CAT_LO),
    (0xFFE0, 0xFFE1, CAT_SC),
    (0xFFE2, 0xFFE2, CAT_SM),
    (0xFFE3, 0xFFE3, CAT_SK),
    (0xFFE4, 0xFFE4, CAT_SO),
    (0xFFE5, 0xFFE6, CAT_SC),
    (0xFFE8, 0xFFE8, CAT_SO),
    (0xFFE9, 0xFFEC, CAT_SM),
    (0xFFED, 0xFFEE, CAT_SO),
    (0xFFF9, 0xFFFB, CAT_CF),
    (0xFFFC, 0xFFFD, CAT_SO),
    (0x10000, 0x1000B, CAT_LO),
    (0x1000D, 0x10026, CAT_LO),
    (0x10028, 0x1003A, CAT_LO),
    (0x1003C, 0x1003D, CAT_LO),
    (0x1003F, 0x1004D, CAT_LO),
    (0x10050, 0x1005D, CAT_LO),
    (0x10080, 0x100FA, CAT_LO),
    (0x10100, 0x10102, CAT_PO),
    (0x10107, 0x10133, CAT_NO),
    (0x10137, 0x1013F, CAT_SO),
    (0x10140, 0x10174, CAT_NL),
    (0x10175, 0x10178, CAT_NO),
    (0x10179, 0x10189, CAT_SO),
    (0x1018A, 0x1018B, CAT_NO),
    (0x1018C, 0x1018E, CAT_SO),
    (0x10190, 0x1019C, CAT_SO),
    (0x101A0, 0x101A0, CAT_SO),
    (0x101D0, 0x101FC, CAT_SO),
    (0x101FD, 0x101FD, CAT_MN),
    (0x10280, 0x1029C, CAT_LO),
    (0x102A0, 0x102D0, CAT_LO),
    (0x102E0, 0x102E0, CAT_MN),
    (0x102E1, 0x102FB, CAT_NO),
    (0x10300, 0x1031F, CAT_LO),
    (0x10320, 0x10323, CAT_NO),
    (0x1032D, 0x10340, CAT_LO),
    (0x10341, 0x10341, CAT_NL),
    (0x10342, 0x10349, CAT_LO),
    (0x1034A, 0x1034A, CAT_NL),
    (0x10350, 0x10375, CAT_LO),
    (0x10376, 0x1037A, CAT_MN),
    (0x10380, 0x1039D, CAT_LO),
    (0x1039F, 0x1039F, CAT_PO),
    (0x103A0, 0x103C3, CAT_LO),
    (0x103C8, 0x103CF, CAT_LO),
    (0x103D0, 0x103D0, CAT_PO),
    (0x103D1, 0x103D5, CAT_NL),
    (0x10400, 0x10427, CAT_LU),
    (0x10428, 0x1044F, CAT_LL),
    (0x10450, 0x1049D, CAT_LO),
    (0x104A0, 0x104A9, CAT_ND),
    (0x104B0, 0x104D3, CAT_LU),
    (0x104D8, 0x104FB, CAT_LL),
    (0x10500, 0x10527, CAT_LO),
    (0x10530, 0x10563, CAT_LO),
    (0x1056F, 0x1056F, CAT_PO),
    (0x10570, 0x1057A, CAT_LU),
    (0x1057C, 0x1058A, CAT_LU),
    (0x1058C, 0x10592, CAT_LU),
    (0x10594, 0x10595, CAT_LU),
    (0x10597, 0x105A1, CAT_LL),
    (0x105A3, 0x105B1, CAT_LL),
    (0x105B3, 0x105B9, CAT_LL),
    (0x105BB, 0x105BC, CAT_LL),
    (0x105C0, 0x105F3, CAT_LO),
    (0x10600, 0x10736, CAT_LO),
    (0x10740, 0x10755, CAT_LO),
    (0x10760, 0x10767, CAT_LO),
    (0x10780, 0x10785, CAT_LM),
    (0x10787, 0x107B0, CAT_LM),
    (0x107B2, 0x107BF, CAT_LM),
    (0x10800, 0x10805, CAT_LO),
    (0x10808, 0x10808, CAT_LO),
    (0x1080A, 0x10835, CAT_LO),
    (0x10837, 0x10838, CAT_LO),
    (0x1083C, 0x1083C, CAT_LO),
    (0x1083F, 0x10855, CAT_LO),
    (0x10857, 0x10857, CAT_PO),
    (0x10858, 0x1085F, CAT_NO),
    (0x10860, 0x10876, CAT_LO),
    (0x10877, 0x10878, CAT_SO),
    (0x10879, 0x1087F, CAT_NO),
    (0x10880, 0x1089E, CAT_LO),
    (0x108A7, 0x108AF, CAT_NO),
    (0x108E0, 0x108F2, CAT_LO),
    (0x108F4, 0x108F5, CAT_LO),
    (0x108FB, 0x108FF, CAT_NO),
    (0x10900, 0x10915, CAT_LO),
    (0x10916, 0x1091B, CAT_NO),
    (0x1091F, 0x1091F, CAT_PO),
    (0x10920, 0x10939, CAT_LO),
    (0x1093F, 0x1093F, CAT_PO),
    (0x10940, 0x10959, CAT_LO),
    (0x10980, 0x109B7, CAT_LO),
    (0x109BC, 0x109BD, CAT_NO),
    (0x109BE, 0x109BF, CAT_LO),
    (0x109C0, 0x109CF, CAT_NO),
    (0x109D2, 0x109FF, CAT_NO),
    (0x10A00, 0x10A00, CAT_LO),
    (0x10A01, 0x10A03, CAT_MN),
    (0x10A05, 0x10A06, CAT_MN),
    (0x10A0C, 0x10A0F, CAT_MN),
    (0x10A10, 0x10A13, CAT_LO),
    (0x10A15, 0x10A17, CAT_LO),
    (0x10A19, 0x10A35, CAT_LO),
    (0x10A38, 0x10A3A, CAT_MN),
    (0x10A3F, 0x10A3F, CAT_MN),
    (0x10A40, 0x10A48, CAT_NO),
    (0x10A50, 0x10A58, CAT_PO),
    (0x10A60, 0x10A7C, CAT_LO),
    (0x10A7D, 0x10A7E, CAT_NO),
    (0x10A7F, 0x10A7F, CAT_PO),
    (0x10A80, 0x10A9C, CAT_LO),
    (0x10A9D, 0x10A9F, CAT_NO),
    (0x10AC0, 0x10AC7, CAT_LO),
    (0x10AC8, 0x10AC8, CAT_SO),
    (0x10AC9, 0x10AE4, CAT_LO),
    (0x10AE5, 0x10AE6, CAT_MN),
    (0x10AEB, 0x10AEF, CAT_NO),
    (0x10AF0, 0x10AF6, CAT_PO),
    (0x10B00, 0x10B35, CAT_LO),
    (0x10B39, 0x10B3F, CAT_PO),
    (0x10B40, 0x10B55, CAT_LO),
    (0x10B58, 0x10B5F, CAT_NO),
    (0x10B60, 0x10B72, CAT_LO),
    (0x10B78, 0x10B7F, CAT_NO),
    (0x10B80, 0x10B91, CAT_LO),
    (0x10B99, 0x10B9C, CAT_PO),
    (0x10BA9, 0x10BAF, CAT_NO),
    (0x10C00, 0x10C48, CAT_LO),
    (0x10C80, 0x10CB2, CAT_LU),
    (0x10CC0, 0x10CF2, CAT_LL),
    (0x10CFA, 0x10CFF, CAT_NO),
    (0x10D00, 0x10D23, CAT_LO),
    (0x10D24, 0x10D27, CAT_MN),
    (0x10D30, 0x10D39, CAT_ND),
    (0x10D40, 0x10D49, CAT_ND),
    (0x10D4A, 0x10D4D, CAT_LO),
    (0x10D4E, 0x10D4E, CAT_LM),
    (0x10D4F, 0x10D4F, CAT_LO),
    (0x10D50, 0x10D65, CAT_LU),
    (0x10D69, 0x10D6D, CAT_MN),
    (0x10D6E, 0x10D6E, CAT_PD),
    (0x10D6F, 0x10D6F, CAT_LM),
    (0x10D70, 0x10D85, CAT_LL),
    (0x10D8E, 0x10D8F, CAT_SM),
    (0x10E60, 0x10E7E, CAT_NO),
    (0x10E80, 0x10EA9, CAT_LO),
    (0x10EAB, 0x10EAC, CAT_MN),
    (0x10EAD, 0x10EAD, CAT_PD),
    (0x10EB0, 0x10EB1, CAT_LO),
    (0x10EC2, 0x10EC4, CAT_LO),
    (0x10EC5, 0x10EC5, CAT_LM),
    (0x10EC6, 0x10EC7, CAT_LO),
    (0x10EC9, 0x10ECA, CAT_SK),
    (0x10ECB, 0x10ECF, CAT_MN),
    (0x10ED0, 0x10ED0, CAT_PO),
    (0x10ED1, 0x10ED8, CAT_SO),
    (0x10ED9, 0x10EEE, CAT_LO),
    (0x10EF0, 0x10EFF, CAT_MN),
    (0x10F00, 0x10F1C, CAT_LO),
    (0x10F1D, 0x10F26, CAT_NO),
    (0x10F27, 0x10F27, CAT_LO),
    (0x10F30, 0x10F45, CAT_LO),
    (0x10F46, 0x10F50, CAT_MN),
    (0x10F51, 0x10F54, CAT_NO),
    (0x10F55, 0x10F59, CAT_PO),
    (0x10F70, 0x10F81, CAT_LO),
    (0x10F82, 0x10F85, CAT_MN),
    (0x10F86, 0x10F89, CAT_PO),
    (0x10FB0, 0x10FC4, CAT_LO),
    (0x10FC5, 0x10FCB, CAT_NO),
    (0x10FE0, 0x10FF6, CAT_LO),
    (0x11000, 0x11000, CAT_MC),
    (0x11001, 0x11001, CAT_MN),
    (0x11002, 0x11002, CAT_MC),
    (0x11003, 0x11037, CAT_LO),
    (0x11038, 0x11046, CAT_MN),
    (0x11047, 0x1104D, CAT_PO),
    (0x11052, 0x11065, CAT_NO),
    (0x11066, 0x1106F, CAT_ND),
    (0x11070, 0x11070, CAT_MN),
    (0x11071, 0x11072, CAT_LO),
    (0x11073, 0x11074, CAT_MN),
    (0x11075, 0x11075, CAT_LO),
    (0x1107F, 0x11081, CAT_MN),
    (0x11082, 0x11082, CAT_MC),
    (0x11083, 0x110AF, CAT_LO),
    (0x110B0, 0x110B2, CAT_MC),
    (0x110B3, 0x110B6, CAT_MN),
    (0x110B7, 0x110B8, CAT_MC),
    (0x110B9, 0x110BA, CAT_MN),
    (0x110BB, 0x110BC, CAT_PO),
    (0x110BD, 0x110BD, CAT_CF),
    (0x110BE, 0x110C1, CAT_PO),
    (0x110C2, 0x110C2, CAT_MN),
    (0x110CD, 0x110CD, CAT_CF),
    (0x110D0, 0x110E8, CAT_LO),
    (0x110F0, 0x110F9, CAT_ND),
    (0x11100, 0x11102, CAT_MN),
    (0x11103, 0x11126, CAT_LO),
    (0x11127, 0x1112B, CAT_MN),
    (0x1112C, 0x1112C, CAT_MC),
    (0x1112D, 0x11134, CAT_MN),
    (0x11136, 0x1113F, CAT_ND),
    (0x11140, 0x11143, CAT_PO),
    (0x11144, 0x11144, CAT_LO),
    (0x11145, 0x11146, CAT_MC),
    (0x11147, 0x11147, CAT_LO),
    (0x11150, 0x11172, CAT_LO),
    (0x11173, 0x11173, CAT_MN),
    (0x11174, 0x11175, CAT_PO),
    (0x11176, 0x11176, CAT_LO),
    (0x11180, 0x11181, CAT_MN),
    (0x11182, 0x11182, CAT_MC),
    (0x11183, 0x111B2, CAT_LO),
    (0x111B3, 0x111B5, CAT_MC),
    (0x111B6, 0x111BE, CAT_MN),
    (0x111BF, 0x111C0, CAT_MC),
    (0x111C1, 0x111C4, CAT_LO),
    (0x111C5, 0x111C8, CAT_PO),
    (0x111C9, 0x111CC, CAT_MN),
    (0x111CD, 0x111CD, CAT_PO),
    (0x111CE, 0x111CE, CAT_MC),
    (0x111CF, 0x111CF, CAT_MN),
    (0x111D0, 0x111D9, CAT_ND),
    (0x111DA, 0x111DA, CAT_LO),
    (0x111DB, 0x111DB, CAT_PO),
    (0x111DC, 0x111DC, CAT_LO),
    (0x111DD, 0x111DF, CAT_PO),
    (0x111E1, 0x111F4, CAT_NO),
    (0x11200, 0x11211, CAT_LO),
    (0x11213, 0x1122B, CAT_LO),
    (0x1122C, 0x1122E, CAT_MC),
    (0x1122F, 0x11231, CAT_MN),
    (0x11232, 0x11233, CAT_MC),
    (0x11234, 0x11234, CAT_MN),
    (0x11235, 0x11235, CAT_MC),
    (0x11236, 0x11237, CAT_MN),
    (0x11238, 0x1123D, CAT_PO),
    (0x1123E, 0x1123E, CAT_MN),
    (0x1123F, 0x11240, CAT_LO),
    (0x11241, 0x11241, CAT_MN),
    (0x11280, 0x11286, CAT_LO),
    (0x11288, 0x11288, CAT_LO),
    (0x1128A, 0x1128D, CAT_LO),
    (0x1128F, 0x1129D, CAT_LO),
    (0x1129F, 0x112A8, CAT_LO),
    (0x112A9, 0x112A9, CAT_PO),
    (0x112B0, 0x112DE, CAT_LO),
    (0x112DF, 0x112DF, CAT_MN),
    (0x112E0, 0x112E2, CAT_MC),
    (0x112E3, 0x112EA, CAT_MN),
    (0x112F0, 0x112F9, CAT_ND),
    (0x11300, 0x11301, CAT_MN),
    (0x11302, 0x11303, CAT_MC),
    (0x11305, 0x1130C, CAT_LO),
    (0x1130F, 0x11310, CAT_LO),
    (0x11313, 0x11328, CAT_LO),
    (0x1132A, 0x11330, CAT_LO),
    (0x11332, 0x11333, CAT_LO),
    (0x11335, 0x11339, CAT_LO),
    (0x1133B, 0x1133C, CAT_MN),
    (0x1133D, 0x1133D, CAT_LO),
    (0x1133E, 0x1133F, CAT_MC),
    (0x11340, 0x11340, CAT_MN),
    (0x11341, 0x11344, CAT_MC),
    (0x11347, 0x11348, CAT_MC),
    (0x1134B, 0x1134D, CAT_MC),
    (0x11350, 0x11350, CAT_LO),
    (0x11357, 0x11357, CAT_MC),
    (0x1135D, 0x11361, CAT_LO),
    (0x11362, 0x11363, CAT_MC),
    (0x11366, 0x1136C, CAT_MN),
    (0x11370, 0x11374, CAT_MN),
    (0x11380, 0x11389, CAT_LO),
    (0x1138B, 0x1138B, CAT_LO),
    (0x1138E, 0x1138E, CAT_LO),
    (0x11390, 0x113B5, CAT_LO),
    (0x113B7, 0x113B7, CAT_LO),
    (0x113B8, 0x113BA, CAT_MC),
    (0x113BB, 0x113C0, CAT_MN),
    (0x113C2, 0x113C2, CAT_MC),
    (0x113C5, 0x113C5, CAT_MC),
    (0x113C7, 0x113CA, CAT_MC),
    (0x113CC, 0x113CD, CAT_MC),
    (0x113CE, 0x113CE, CAT_MN),
    (0x113CF, 0x113CF, CAT_MC),
    (0x113D0, 0x113D0, CAT_MN),
    (0x113D1, 0x113D1, CAT_LO),
    (0x113D2, 0x113D2, CAT_MN),
    (0x113D3, 0x113D3, CAT_LO),
    (0x113D4, 0x113D5, CAT_PO),
    (0x113D7, 0x113D8, CAT_PO),
    (0x113E1, 0x113E2, CAT_MN),
    (0x11400, 0x11434, CAT_LO),
    (0x11435, 0x11437, CAT_MC),
    (0x11438, 0x1143F, CAT_MN),
    (0x11440, 0x11441, CAT_MC),
    (0x11442, 0x11444, CAT_MN),
    (0x11445, 0x11445, CAT_MC),
    (0x11446, 0x11446, CAT_MN),
    (0x11447, 0x1144A, CAT_LO),
    (0x1144B, 0x1144F, CAT_PO),
    (0x11450, 0x11459, CAT_ND),
    (0x1145A, 0x1145B, CAT_PO),
    (0x1145D, 0x1145D, CAT_PO),
    (0x1145E, 0x1145E, CAT_MN),
    (0x1145F, 0x11461, CAT_LO),
    (0x11480, 0x114AF, CAT_LO),
    (0x114B0, 0x114B2, CAT_MC),
    (0x114B3, 0x114B8, CAT_MN),
    (0x114B9, 0x114B9, CAT_MC),
    (0x114BA, 0x114BA, CAT_MN),
    (0x114BB, 0x114BE, CAT_MC),
    (0x114BF, 0x114C0, CAT_MN),
    (0x114C1, 0x114C1, CAT_MC),
    (0x114C2, 0x114C3, CAT_MN),
    (0x114C4, 0x114C5, CAT_LO),
    (0x114C6, 0x114C6, CAT_PO),
    (0x114C7, 0x114C7, CAT_LO),
    (0x114D0, 0x114D9, CAT_ND),
    (0x11580, 0x115AE, CAT_LO),
    (0x115AF, 0x115B1, CAT_MC),
    (0x115B2, 0x115B5, CAT_MN),
    (0x115B8, 0x115BB, CAT_MC),
    (0x115BC, 0x115BD, CAT_MN),
    (0x115BE, 0x115BE, CAT_MC),
    (0x115BF, 0x115C0, CAT_MN),
    (0x115C1, 0x115D7, CAT_PO),
    (0x115D8, 0x115DB, CAT_LO),
    (0x115DC, 0x115DD, CAT_MN),
    (0x11600, 0x1162F, CAT_LO),
    (0x11630, 0x11632, CAT_MC),
    (0x11633, 0x1163A, CAT_MN),
    (0x1163B, 0x1163C, CAT_MC),
    (0x1163D, 0x1163D, CAT_MN),
    (0x1163E, 0x1163E, CAT_MC),
    (0x1163F, 0x11640, CAT_MN),
    (0x11641, 0x11643, CAT_PO),
    (0x11644, 0x11644, CAT_LO),
    (0x11650, 0x11659, CAT_ND),
    (0x11660, 0x1166C, CAT_PO),
    (0x11680, 0x116AA, CAT_LO),
    (0x116AB, 0x116AB, CAT_MN),
    (0x116AC, 0x116AC, CAT_MC),
    (0x116AD, 0x116AD, CAT_MN),
    (0x116AE, 0x116AF, CAT_MC),
    (0x116B0, 0x116B5, CAT_MN),
    (0x116B6, 0x116B6, CAT_MC),
    (0x116B7, 0x116B7, CAT_MN),
    (0x116B8, 0x116B8, CAT_LO),
    (0x116B9, 0x116B9, CAT_PO),
    (0x116C0, 0x116C9, CAT_ND),
    (0x116D0, 0x116E3, CAT_ND),
    (0x11700, 0x1171A, CAT_LO),
    (0x1171D, 0x1171D, CAT_MN),
    (0x1171E, 0x1171E, CAT_MC),
    (0x1171F, 0x1171F, CAT_MN),
    (0x11720, 0x11721, CAT_MC),
    (0x11722, 0x11725, CAT_MN),
    (0x11726, 0x11726, CAT_MC),
    (0x11727, 0x1172B, CAT_MN),
    (0x11730, 0x11739, CAT_ND),
    (0x1173A, 0x1173B, CAT_NO),
    (0x1173C, 0x1173E, CAT_PO),
    (0x1173F, 0x1173F, CAT_SO),
    (0x11740, 0x11746, CAT_LO),
    (0x11800, 0x1182B, CAT_LO),
    (0x1182C, 0x1182E, CAT_MC),
    (0x1182F, 0x11837, CAT_MN),
    (0x11838, 0x11838, CAT_MC),
    (0x11839, 0x1183A, CAT_MN),
    (0x1183B, 0x1183B, CAT_PO),
    (0x118A0, 0x118BF, CAT_LU),
    (0x118C0, 0x118DF, CAT_LL),
    (0x118E0, 0x118E9, CAT_ND),
    (0x118EA, 0x118F2, CAT_NO),
    (0x118FF, 0x11906, CAT_LO),
    (0x11909, 0x11909, CAT_LO),
    (0x1190C, 0x11913, CAT_LO),
    (0x11915, 0x11916, CAT_LO),
    (0x11918, 0x1192F, CAT_LO),
    (0x11930, 0x11935, CAT_MC),
    (0x11937, 0x11938, CAT_MC),
    (0x1193B, 0x1193C, CAT_MN),
    (0x1193D, 0x1193D, CAT_MC),
    (0x1193E, 0x1193E, CAT_MN),
    (0x1193F, 0x1193F, CAT_LO),
    (0x11940, 0x11940, CAT_MC),
    (0x11941, 0x11941, CAT_LO),
    (0x11942, 0x11942, CAT_MC),
    (0x11943, 0x11943, CAT_MN),
    (0x11944, 0x11946, CAT_PO),
    (0x11950, 0x11959, CAT_ND),
    (0x119A0, 0x119A7, CAT_LO),
    (0x119AA, 0x119D0, CAT_LO),
    (0x119D1, 0x119D3, CAT_MC),
    (0x119D4, 0x119D7, CAT_MN),
    (0x119DA, 0x119DB, CAT_MN),
    (0x119DC, 0x119DF, CAT_MC),
    (0x119E0, 0x119E0, CAT_MN),
    (0x119E1, 0x119E1, CAT_LO),
    (0x119E2, 0x119E2, CAT_PO),
    (0x119E3, 0x119E3, CAT_LO),
    (0x119E4, 0x119E4, CAT_MC),
    (0x11A00, 0x11A00, CAT_LO),
    (0x11A01, 0x11A0A, CAT_MN),
    (0x11A0B, 0x11A32, CAT_LO),
    (0x11A33, 0x11A38, CAT_MN),
    (0x11A39, 0x11A39, CAT_MC),
    (0x11A3A, 0x11A3A, CAT_LO),
    (0x11A3B, 0x11A3E, CAT_MN),
    (0x11A3F, 0x11A46, CAT_PO),
    (0x11A47, 0x11A47, CAT_MN),
    (0x11A50, 0x11A50, CAT_LO),
    (0x11A51, 0x11A56, CAT_MN),
    (0x11A57, 0x11A58, CAT_MC),
    (0x11A59, 0x11A5B, CAT_MN),
    (0x11A5C, 0x11A89, CAT_LO),
    (0x11A8A, 0x11A96, CAT_MN),
    (0x11A97, 0x11A97, CAT_MC),
    (0x11A98, 0x11A99, CAT_MN),
    (0x11A9A, 0x11A9C, CAT_PO),
    (0x11A9D, 0x11A9D, CAT_LO),
    (0x11A9E, 0x11AA2, CAT_PO),
    (0x11AB0, 0x11AF8, CAT_LO),
    (0x11B00, 0x11B09, CAT_PO),
    (0x11B0A, 0x11B0A, CAT_LO),
    (0x11B60, 0x11B60, CAT_MN),
    (0x11B61, 0x11B61, CAT_MC),
    (0x11B62, 0x11B64, CAT_MN),
    (0x11B65, 0x11B65, CAT_MC),
    (0x11B66, 0x11B66, CAT_MN),
    (0x11B67, 0x11B67, CAT_MC),
    (0x11BC0, 0x11BE0, CAT_LO),
    (0x11BE1, 0x11BE1, CAT_PO),
    (0x11BF0, 0x11BF9, CAT_ND),
    (0x11C00, 0x11C08, CAT_LO),
    (0x11C0A, 0x11C2E, CAT_LO),
    (0x11C2F, 0x11C2F, CAT_MC),
    (0x11C30, 0x11C36, CAT_MN),
    (0x11C38, 0x11C3D, CAT_MN),
    (0x11C3E, 0x11C3E, CAT_MC),
    (0x11C3F, 0x11C3F, CAT_MN),
    (0x11C40, 0x11C40, CAT_LO),
    (0x11C41, 0x11C45, CAT_PO),
    (0x11C50, 0x11C59, CAT_ND),
    (0x11C5A, 0x11C6C, CAT_NO),
    (0x11C70, 0x11C71, CAT_PO),
    (0x11C72, 0x11C8F, CAT_LO),
    (0x11C92, 0x11CA7, CAT_MN),
    (0x11CA9, 0x11CA9, CAT_MC),
    (0x11CAA, 0x11CB0, CAT_MN),
    (0x11CB1, 0x11CB1, CAT_MC),
    (0x11CB2, 0x11CB3, CAT_MN),
    (0x11CB4, 0x11CB4, CAT_MC),
    (0x11CB5, 0x11CB6, CAT_MN),
    (0x11D00, 0x11D06, CAT_LO),
    (0x11D08, 0x11D09, CAT_LO),
    (0x11D0B, 0x11D30, CAT_LO),
    (0x11D31, 0x11D36, CAT_MN),
    (0x11D3A, 0x11D3A, CAT_MN),
    (0x11D3C, 0x11D3D, CAT_MN),
    (0x11D3F, 0x11D45, CAT_MN),
    (0x11D46, 0x11D46, CAT_LO),
    (0x11D47, 0x11D47, CAT_MN),
    (0x11D50, 0x11D59, CAT_ND),
    (0x11D60, 0x11D65, CAT_LO),
    (0x11D67, 0x11D68, CAT_LO),
    (0x11D6A, 0x11D89, CAT_LO),
    (0x11D8A, 0x11D8E, CAT_MC),
    (0x11D90, 0x11D91, CAT_MN),
    (0x11D93, 0x11D94, CAT_MC),
    (0x11D95, 0x11D95, CAT_MN),
    (0x11D96, 0x11D96, CAT_MC),
    (0x11D97, 0x11D97, CAT_MN),
    (0x11D98, 0x11D98, CAT_LO),
    (0x11DA0, 0x11DA9, CAT_ND),
    (0x11DB0, 0x11DD8, CAT_LO),
    (0x11DD9, 0x11DD9, CAT_LM),
    (0x11DDA, 0x11DDB, CAT_LO),
    (0x11DE0, 0x11DE9, CAT_ND),
    (0x11DF0, 0x11DF0, CAT_MN),
    (0x11DF1, 0x11DF1, CAT_LO),
    (0x11EE0, 0x11EF2, CAT_LO),
    (0x11EF3, 0x11EF4, CAT_MN),
    (0x11EF5, 0x11EF6, CAT_MC),
    (0x11EF7, 0x11EF8, CAT_PO),
    (0x11F00, 0x11F01, CAT_MN),
    (0x11F02, 0x11F02, CAT_LO),
    (0x11F03, 0x11F03, CAT_MC),
    (0x11F04, 0x11F10, CAT_LO),
    (0x11F12, 0x11F33, CAT_LO),
    (0x11F34, 0x11F35, CAT_MC),
    (0x11F36, 0x11F3A, CAT_MN),
    (0x11F3E, 0x11F3F, CAT_MC),
    (0x11F40, 0x11F40, CAT_MN),
    (0x11F41, 0x11F41, CAT_MC),
    (0x11F42, 0x11F42, CAT_MN),
    (0x11F43, 0x11F4F, CAT_PO),
    (0x11F50, 0x11F59, CAT_ND),
    (0x11F5A, 0x11F5A, CAT_MN),
    (0x11FB0, 0x11FB0, CAT_LO),
    (0x11FC0, 0x11FD4, CAT_NO),
    (0x11FD5, 0x11FDC, CAT_SO),
    (0x11FDD, 0x11FE0, CAT_SC),
    (0x11FE1, 0x11FF1, CAT_SO),
    (0x11FFF, 0x11FFF, CAT_PO),
    (0x12000, 0x12399, CAT_LO),
    (0x12400, 0x1246F, CAT_NL),
    (0x12470, 0x12474, CAT_PO),
    (0x12475, 0x1247F, CAT_NL),
    (0x12480, 0x12543, CAT_LO),
    (0x12550, 0x12686, CAT_NL),
    (0x12F90, 0x12FF0, CAT_LO),
    (0x12FF1, 0x12FF2, CAT_PO),
    (0x13000, 0x1342F, CAT_LO),
    (0x13430, 0x1343F, CAT_CF),
    (0x13440, 0x13440, CAT_MN),
    (0x13441, 0x13446, CAT_LO),
    (0x13447, 0x13455, CAT_MN),
    (0x13460, 0x143FA, CAT_LO),
    (0x14400, 0x14646, CAT_LO),
    (0x16100, 0x1611D, CAT_LO),
    (0x1611E, 0x16129, CAT_MN),
    (0x1612A, 0x1612C, CAT_MC),
    (0x1612D, 0x1612F, CAT_MN),
    (0x16130, 0x16139, CAT_ND),
    (0x16800, 0x16A38, CAT_LO),
    (0x16A40, 0x16A5E, CAT_LO),
    (0x16A60, 0x16A69, CAT_ND),
    (0x16A6E, 0x16A6F, CAT_PO),
    (0x16A70, 0x16ABE, CAT_LO),
    (0x16AC0, 0x16AC9, CAT_ND),
    (0x16AD0, 0x16AED, CAT_LO),
    (0x16AF0, 0x16AF4, CAT_MN),
    (0x16AF5, 0x16AF5, CAT_PO),
    (0x16B00, 0x16B2F, CAT_LO),
    (0x16B30, 0x16B36, CAT_MN),
    (0x16B37, 0x16B3B, CAT_PO),
    (0x16B3C, 0x16B3F, CAT_SO),
    (0x16B40, 0x16B43, CAT_LM),
    (0x16B44, 0x16B44, CAT_PO),
    (0x16B45, 0x16B45, CAT_SO),
    (0x16B50, 0x16B59, CAT_ND),
    (0x16B5B, 0x16B61, CAT_NO),
    (0x16B63, 0x16B77, CAT_LO),
    (0x16B7D, 0x16B8F, CAT_LO),
    (0x16D40, 0x16D42, CAT_LM),
    (0x16D43, 0x16D6A, CAT_LO),
    (0x16D6B, 0x16D6C, CAT_LM),
    (0x16D6D, 0x16D6F, CAT_PO),
    (0x16D70, 0x16D79, CAT_ND),
    (0x16E40, 0x16E5F, CAT_LU),
    (0x16E60, 0x16E7F, CAT_LL),
    (0x16E80, 0x16E96, CAT_NO),
    (0x16E97, 0x16E9A, CAT_PO),
    (0x16EA0, 0x16EB8, CAT_LU),
    (0x16EBB, 0x16ED3, CAT_LL),
    (0x16F00, 0x16F4A, CAT_LO),
    (0x16F4F, 0x16F4F, CAT_MN),
    (0x16F50, 0x16F50, CAT_LO),
    (0x16F51, 0x16F87, CAT_MC),
    (0x16F8F, 0x16F92, CAT_MN),
    (0x16F93, 0x16F9F, CAT_LM),
    (0x16FE0, 0x16FE1, CAT_LM),
    (0x16FE2, 0x16FE2, CAT_PO),
    (0x16FE3, 0x16FE3, CAT_LM),
    (0x16FE4, 0x16FE4, CAT_MN),
    (0x16FF0, 0x16FF1, CAT_MC),
    (0x16FF2, 0x16FF3, CAT_LM),
    (0x16FF4, 0x16FF6, CAT_NL),
    (0x17000, 0x18CDA, CAT_LO),
    (0x18CFF, 0x18D20, CAT_LO),
    (0x18D80, 0x18DF2, CAT_LO),
    (0x18E00, 0x19191, CAT_LO),
    (0x191A0, 0x191D2, CAT_LO),
    (0x1AFF0, 0x1AFF3, CAT_LM),
    (0x1AFF5, 0x1AFFB, CAT_LM),
    (0x1AFFD, 0x1AFFE, CAT_LM),
    (0x1B000, 0x1B128, CAT_LO),
    (0x1B132, 0x1B132, CAT_LO),
    (0x1B150, 0x1B152, CAT_LO),
    (0x1B155, 0x1B155, CAT_LO),
    (0x1B164, 0x1B168, CAT_LO),
    (0x1B170, 0x1B2FB, CAT_LO),
    (0x1BC00, 0x1BC6A, CAT_LO),
    (0x1BC70, 0x1BC7C, CAT_LO),
    (0x1BC80, 0x1BC88, CAT_LO),
    (0x1BC90, 0x1BC99, CAT_LO),
    (0x1BC9C, 0x1BC9C, CAT_SO),
    (0x1BC9D, 0x1BC9E, CAT_MN),
    (0x1BC9F, 0x1BC9F, CAT_PO),
    (0x1BCA0, 0x1BCA3, CAT_CF),
    (0x1CC00, 0x1CCEF, CAT_SO),
    (0x1CCF0, 0x1CCF9, CAT_ND),
    (0x1CCFA, 0x1CCFC, CAT_SO),
    (0x1CD00, 0x1CEB3, CAT_SO),
    (0x1CEBA, 0x1CED0, CAT_SO),
    (0x1CED2, 0x1CED4, CAT_SO),
    (0x1CEDD, 0x1CEDF, CAT_SM),
    (0x1CEE0, 0x1CEEF, CAT_SO),
    (0x1CEF0, 0x1CEFD, CAT_SM),
    (0x1CF00, 0x1CF2D, CAT_MN),
    (0x1CF30, 0x1CF46, CAT_MN),
    (0x1CF50, 0x1CFC3, CAT_SO),
    (0x1D000, 0x1D0F5, CAT_SO),
    (0x1D100, 0x1D126, CAT_SO),
    (0x1D127, 0x1D128, CAT_MN),
    (0x1D129, 0x1D164, CAT_SO),
    (0x1D165, 0x1D166, CAT_MC),
    (0x1D167, 0x1D169, CAT_MN),
    (0x1D16A, 0x1D16C, CAT_SO),
    (0x1D16D, 0x1D172, CAT_MC),
    (0x1D173, 0x1D17A, CAT_CF),
    (0x1D17B, 0x1D182, CAT_MN),
    (0x1D183, 0x1D184, CAT_SO),
    (0x1D185, 0x1D18B, CAT_MN),
    (0x1D18C, 0x1D1A9, CAT_SO),
    (0x1D1AA, 0x1D1AD, CAT_MN),
    (0x1D1AE, 0x1D241, CAT_SO),
    (0x1D242, 0x1D244, CAT_MN),
    (0x1D245, 0x1D245, CAT_SO),
    (0x1D250, 0x1D252, CAT_MC),
    (0x1D253, 0x1D25A, CAT_SO),
    (0x1D25B, 0x1D25C, CAT_MN),
    (0x1D25D, 0x1D25E, CAT_SO),
    (0x1D25F, 0x1D25F, CAT_MC),
    (0x1D260, 0x1D27F, CAT_SO),
    (0x1D280, 0x1D281, CAT_MC),
    (0x1D2C0, 0x1D2D3, CAT_NO),
    (0x1D2E0, 0x1D2F3, CAT_NO),
    (0x1D300, 0x1D356, CAT_SO),
    (0x1D360, 0x1D378, CAT_NO),
    (0x1D400, 0x1D419, CAT_LU),
    (0x1D41A, 0x1D433, CAT_LL),
    (0x1D434, 0x1D44D, CAT_LU),
    (0x1D44E, 0x1D454, CAT_LL),
    (0x1D456, 0x1D467, CAT_LL),
    (0x1D468, 0x1D481, CAT_LU),
    (0x1D482, 0x1D49B, CAT_LL),
    (0x1D49C, 0x1D49C, CAT_LU),
    (0x1D49E, 0x1D49F, CAT_LU),
    (0x1D4A2, 0x1D4A2, CAT_LU),
    (0x1D4A5, 0x1D4A6, CAT_LU),
    (0x1D4A9, 0x1D4AC, CAT_LU),
    (0x1D4AE, 0x1D4B5, CAT_LU),
    (0x1D4B6, 0x1D4B9, CAT_LL),
    (0x1D4BB, 0x1D4BB, CAT_LL),
    (0x1D4BD, 0x1D4C3, CAT_LL),
    (0x1D4C5, 0x1D4CF, CAT_LL),
    (0x1D4D0, 0x1D4E9, CAT_LU),
    (0x1D4EA, 0x1D503, CAT_LL),
    (0x1D504, 0x1D505, CAT_LU),
    (0x1D507, 0x1D50A, CAT_LU),
    (0x1D50D, 0x1D514, CAT_LU),
    (0x1D516, 0x1D51C, CAT_LU),
    (0x1D51E, 0x1D537, CAT_LL),
    (0x1D538, 0x1D539, CAT_LU),
    (0x1D53B, 0x1D53E, CAT_LU),
    (0x1D540, 0x1D544, CAT_LU),
    (0x1D546, 0x1D546, CAT_LU),
    (0x1D54A, 0x1D550, CAT_LU),
    (0x1D552, 0x1D56B, CAT_LL),
    (0x1D56C, 0x1D585, CAT_LU),
    (0x1D586, 0x1D59F, CAT_LL),
    (0x1D5A0, 0x1D5B9, CAT_LU),
    (0x1D5BA, 0x1D5D3, CAT_LL),
    (0x1D5D4, 0x1D5ED, CAT_LU),
    (0x1D5EE, 0x1D607, CAT_LL),
    (0x1D608, 0x1D621, CAT_LU),
    (0x1D622, 0x1D63B, CAT_LL),
    (0x1D63C, 0x1D655, CAT_LU),
    (0x1D656, 0x1D66F, CAT_LL),
    (0x1D670, 0x1D689, CAT_LU),
    (0x1D68A, 0x1D6A6, CAT_LL),
    (0x1D6A8, 0x1D6C0, CAT_LU),
    (0x1D6C1, 0x1D6C1, CAT_SM),
    (0x1D6C2, 0x1D6DA, CAT_LL),
    (0x1D6DB, 0x1D6DB, CAT_SM),
    (0x1D6DC, 0x1D6E1, CAT_LL),
    (0x1D6E2, 0x1D6FA, CAT_LU),
    (0x1D6FB, 0x1D6FB, CAT_SM),
    (0x1D6FC, 0x1D714, CAT_LL),
    (0x1D715, 0x1D715, CAT_SM),
    (0x1D716, 0x1D71B, CAT_LL),
    (0x1D71C, 0x1D734, CAT_LU),
    (0x1D735, 0x1D735, CAT_SM),
    (0x1D736, 0x1D74E, CAT_LL),
    (0x1D74F, 0x1D74F, CAT_SM),
    (0x1D750, 0x1D755, CAT_LL),
    (0x1D756, 0x1D76E, CAT_LU),
    (0x1D76F, 0x1D76F, CAT_SM),
    (0x1D770, 0x1D788, CAT_LL),
    (0x1D789, 0x1D789, CAT_SM),
    (0x1D78A, 0x1D78F, CAT_LL),
    (0x1D790, 0x1D7A8, CAT_LU),
    (0x1D7A9, 0x1D7A9, CAT_SM),
    (0x1D7AA, 0x1D7C2, CAT_LL),
    (0x1D7C3, 0x1D7C3, CAT_SM),
    (0x1D7C4, 0x1D7C9, CAT_LL),
    (0x1D7CA, 0x1D7CA, CAT_LU),
    (0x1D7CB, 0x1D7CB, CAT_LL),
    (0x1D7CE, 0x1D7FF, CAT_ND),
    (0x1D800, 0x1D9FF, CAT_SO),
    (0x1DA00, 0x1DA36, CAT_MN),
    (0x1DA37, 0x1DA3A, CAT_SO),
    (0x1DA3B, 0x1DA6C, CAT_MN),
    (0x1DA6D, 0x1DA74, CAT_SO),
    (0x1DA75, 0x1DA75, CAT_MN),
    (0x1DA76, 0x1DA83, CAT_SO),
    (0x1DA84, 0x1DA84, CAT_MN),
    (0x1DA85, 0x1DA86, CAT_SO),
    (0x1DA87, 0x1DA8B, CAT_PO),
    (0x1DA9B, 0x1DA9F, CAT_MN),
    (0x1DAA1, 0x1DAAF, CAT_MN),
    (0x1DB00, 0x1DB1C, CAT_SM),
    (0x1DF00, 0x1DF09, CAT_LL),
    (0x1DF0A, 0x1DF0A, CAT_LO),
    (0x1DF0B, 0x1DF3F, CAT_LL),
    (0x1DF40, 0x1DF40, CAT_LU),
    (0x1DF41, 0x1DF47, CAT_LL),
    (0x1DF48, 0x1DF48, CAT_LU),
    (0x1DF49, 0x1DF49, CAT_LL),
    (0x1DF4A, 0x1DF4A, CAT_LU),
    (0x1DF4B, 0x1DF4C, CAT_LL),
    (0x1DF4D, 0x1DF4D, CAT_LU),
    (0x1DF4E, 0x1DF50, CAT_LL),
    (0x1DF51, 0x1DF51, CAT_LU),
    (0x1DF52, 0x1DF67, CAT_LL),
    (0x1DF68, 0x1DF68, CAT_LU),
    (0x1DF69, 0x1DF69, CAT_LL),
    (0x1DF6A, 0x1DF6A, CAT_LU),
    (0x1DF6B, 0x1DF6B, CAT_LL),
    (0x1DF6C, 0x1DF6C, CAT_LU),
    (0x1DF6D, 0x1DF6D, CAT_LL),
    (0x1DF6E, 0x1DF6E, CAT_LU),
    (0x1DF6F, 0x1DF71, CAT_LL),
    (0x1DF72, 0x1DF72, CAT_LU),
    (0x1DF73, 0x1DF73, CAT_LL),
    (0x1DF74, 0x1DF74, CAT_LU),
    (0x1DF75, 0x1DF75, CAT_LL),
    (0x1DF76, 0x1DF76, CAT_LU),
    (0x1DF77, 0x1DF77, CAT_LL),
    (0x1DF78, 0x1DF78, CAT_LU),
    (0x1DF79, 0x1DF79, CAT_LL),
    (0x1DF7A, 0x1DF7A, CAT_LU),
    (0x1DF7B, 0x1DF7B, CAT_LL),
    (0x1DF7C, 0x1DF7C, CAT_LU),
    (0x1DF7D, 0x1DF7D, CAT_LL),
    (0x1DF7E, 0x1DF7E, CAT_LU),
    (0x1DF7F, 0x1DF7F, CAT_LL),
    (0x1DF80, 0x1DF81, CAT_LO),
    (0x1DF90, 0x1DF96, CAT_LL),
    (0x1DFCD, 0x1DFFF, CAT_LM),
    (0x1E000, 0x1E006, CAT_MN),
    (0x1E008, 0x1E018, CAT_MN),
    (0x1E01B, 0x1E021, CAT_MN),
    (0x1E023, 0x1E024, CAT_MN),
    (0x1E026, 0x1E02A, CAT_MN),
    (0x1E030, 0x1E06D, CAT_LM),
    (0x1E08F, 0x1E08F, CAT_MN),
    (0x1E100, 0x1E12C, CAT_LO),
    (0x1E130, 0x1E136, CAT_MN),
    (0x1E137, 0x1E13D, CAT_LM),
    (0x1E140, 0x1E149, CAT_ND),
    (0x1E14E, 0x1E14E, CAT_LO),
    (0x1E14F, 0x1E14F, CAT_SO),
    (0x1E290, 0x1E2AD, CAT_LO),
    (0x1E2AE, 0x1E2AE, CAT_MN),
    (0x1E2C0, 0x1E2EB, CAT_LO),
    (0x1E2EC, 0x1E2EF, CAT_MN),
    (0x1E2F0, 0x1E2F9, CAT_ND),
    (0x1E2FF, 0x1E2FF, CAT_SC),
    (0x1E4D0, 0x1E4EA, CAT_LO),
    (0x1E4EB, 0x1E4EB, CAT_LM),
    (0x1E4EC, 0x1E4EF, CAT_MN),
    (0x1E4F0, 0x1E4F9, CAT_ND),
    (0x1E5D0, 0x1E5ED, CAT_LO),
    (0x1E5EE, 0x1E5EF, CAT_MN),
    (0x1E5F0, 0x1E5F0, CAT_LO),
    (0x1E5F1, 0x1E5FA, CAT_ND),
    (0x1E5FF, 0x1E5FF, CAT_PO),
    (0x1E6C0, 0x1E6DE, CAT_LO),
    (0x1E6E0, 0x1E6E2, CAT_LO),
    (0x1E6E3, 0x1E6E3, CAT_MN),
    (0x1E6E4, 0x1E6E5, CAT_LO),
    (0x1E6E6, 0x1E6E6, CAT_MN),
    (0x1E6E7, 0x1E6ED, CAT_LO),
    (0x1E6EE, 0x1E6EF, CAT_MN),
    (0x1E6F0, 0x1E6F4, CAT_LO),
    (0x1E6F5, 0x1E6F5, CAT_MN),
    (0x1E6FE, 0x1E6FE, CAT_LO),
    (0x1E6FF, 0x1E6FF, CAT_LM),
    (0x1E7E0, 0x1E7E6, CAT_LO),
    (0x1E7E8, 0x1E7EB, CAT_LO),
    (0x1E7ED, 0x1E7EE, CAT_LO),
    (0x1E7F0, 0x1E7FE, CAT_LO),
    (0x1E800, 0x1E8C4, CAT_LO),
    (0x1E8C7, 0x1E8CF, CAT_NO),
    (0x1E8D0, 0x1E8D6, CAT_MN),
    (0x1E900, 0x1E921, CAT_LU),
    (0x1E922, 0x1E943, CAT_LL),
    (0x1E944, 0x1E94A, CAT_MN),
    (0x1E94B, 0x1E94B, CAT_LM),
    (0x1E950, 0x1E959, CAT_ND),
    (0x1E95E, 0x1E95F, CAT_PO),
    (0x1EC71, 0x1ECAB, CAT_NO),
    (0x1ECAC, 0x1ECAC, CAT_SO),
    (0x1ECAD, 0x1ECAF, CAT_NO),
    (0x1ECB0, 0x1ECB0, CAT_SC),
    (0x1ECB1, 0x1ECB4, CAT_NO),
    (0x1ED01, 0x1ED2D, CAT_NO),
    (0x1ED2E, 0x1ED2E, CAT_SO),
    (0x1ED2F, 0x1ED3D, CAT_NO),
    (0x1EE00, 0x1EE03, CAT_LO),
    (0x1EE05, 0x1EE1F, CAT_LO),
    (0x1EE21, 0x1EE22, CAT_LO),
    (0x1EE24, 0x1EE24, CAT_LO),
    (0x1EE27, 0x1EE27, CAT_LO),
    (0x1EE29, 0x1EE32, CAT_LO),
    (0x1EE34, 0x1EE37, CAT_LO),
    (0x1EE39, 0x1EE39, CAT_LO),
    (0x1EE3B, 0x1EE3B, CAT_LO),
    (0x1EE42, 0x1EE42, CAT_LO),
    (0x1EE47, 0x1EE47, CAT_LO),
    (0x1EE49, 0x1EE49, CAT_LO),
    (0x1EE4B, 0x1EE4B, CAT_LO),
    (0x1EE4D, 0x1EE4F, CAT_LO),
    (0x1EE51, 0x1EE52, CAT_LO),
    (0x1EE54, 0x1EE54, CAT_LO),
    (0x1EE57, 0x1EE57, CAT_LO),
    (0x1EE59, 0x1EE59, CAT_LO),
    (0x1EE5B, 0x1EE5B, CAT_LO),
    (0x1EE5D, 0x1EE5D, CAT_LO),
    (0x1EE5F, 0x1EE5F, CAT_LO),
    (0x1EE61, 0x1EE62, CAT_LO),
    (0x1EE64, 0x1EE64, CAT_LO),
    (0x1EE67, 0x1EE6A, CAT_LO),
    (0x1EE6C, 0x1EE72, CAT_LO),
    (0x1EE74, 0x1EE77, CAT_LO),
    (0x1EE79, 0x1EE7C, CAT_LO),
    (0x1EE7E, 0x1EE7E, CAT_LO),
    (0x1EE80, 0x1EE89, CAT_LO),
    (0x1EE8B, 0x1EE9B, CAT_LO),
    (0x1EEA1, 0x1EEA3, CAT_LO),
    (0x1EEA5, 0x1EEA9, CAT_LO),
    (0x1EEAB, 0x1EEBB, CAT_LO),
    (0x1EEF0, 0x1EEF1, CAT_SM),
    (0x1F000, 0x1F02B, CAT_SO),
    (0x1F030, 0x1F093, CAT_SO),
    (0x1F0A0, 0x1F0AE, CAT_SO),
    (0x1F0B1, 0x1F0BF, CAT_SO),
    (0x1F0C1, 0x1F0CF, CAT_SO),
    (0x1F0D1, 0x1F0F5, CAT_SO),
    (0x1F100, 0x1F10C, CAT_NO),
    (0x1F10D, 0x1F1AE, CAT_SO),
    (0x1F1E6, 0x1F202, CAT_SO),
    (0x1F210, 0x1F23B, CAT_SO),
    (0x1F240, 0x1F248, CAT_SO),
    (0x1F250, 0x1F251, CAT_SO),
    (0x1F260, 0x1F265, CAT_SO),
    (0x1F300, 0x1F3FA, CAT_SO),
    (0x1F3FB, 0x1F3FF, CAT_SK),
    (0x1F400, 0x1F6D9, CAT_SO),
    (0x1F6DC, 0x1F6EC, CAT_SO),
    (0x1F6F0, 0x1F6FC, CAT_SO),
    (0x1F700, 0x1F7DB, CAT_SO),
    (0x1F7E0, 0x1F7EB, CAT_SO),
    (0x1F7F0, 0x1F80B, CAT_SO),
    (0x1F810, 0x1F847, CAT_SO),
    (0x1F850, 0x1F859, CAT_SO),
    (0x1F860, 0x1F887, CAT_SO),
    (0x1F890, 0x1F8AD, CAT_SO),
    (0x1F8B0, 0x1F8BB, CAT_SO),
    (0x1F8C0, 0x1F8C1, CAT_SO),
    (0x1F8D0, 0x1F8D8, CAT_SM),
    (0x1F900, 0x1FA57, CAT_SO),
    (0x1FA60, 0x1FA6D, CAT_SO),
    (0x1FA70, 0x1FA7C, CAT_SO),
    (0x1FA80, 0x1FAC6, CAT_SO),
    (0x1FAC8, 0x1FAC8, CAT_SO),
    (0x1FACC, 0x1FADD, CAT_SO),
    (0x1FADF, 0x1FAEB, CAT_SO),
    (0x1FAEF, 0x1FAFA, CAT_SO),
    (0x1FB00, 0x1FB92, CAT_SO),
    (0x1FB94, 0x1FBEF, CAT_SO),
    (0x1FBF0, 0x1FBF9, CAT_ND),
    (0x1FBFA, 0x1FBFA, CAT_SO),
    (0x20000, 0x2A6DF, CAT_LO),
    (0x2A700, 0x2B81E, CAT_LO),
    (0x2B820, 0x2CEAD, CAT_LO),
    (0x2CEB0, 0x2EBE0, CAT_LO),
    (0x2EBF0, 0x2EE5D, CAT_LO),
    (0x2F800, 0x2FA1D, CAT_LO),
    (0x30000, 0x3134A, CAT_LO),
    (0x31350, 0x33479, CAT_LO),
    (0x3D000, 0x3FC3F, CAT_LO),
    (0xE0001, 0xE0001, CAT_CF),
    (0xE0020, 0xE007F, CAT_CF),
    (0xE0100, 0xE01EF, CAT_MN),
];

/// The general category of `scalar`, or `None` for an unassigned scalar (and
/// for anything above the Unicode range, which is not a character at all).
fn category_of(scalar: u32) -> Option<u8> {
    if scalar > MAX_SCALAR {
        return None;
    }
    let index = CATEGORY_RANGES
        .binary_search_by(|&(start, end, _)| {
            if end < scalar {
                Ordering::Less
            } else if start > scalar {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        })
        .ok()?;
    Some(CATEGORY_RANGES[index].2)
}

/// A set of Unicode scalar values, stored as sorted disjoint inclusive ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ScalarSet {
    ranges: Vec<(u32, u32)>,
}

impl ScalarSet {
    /// Sorts, clamps and merges ranges, so every operation can assume the
    /// canonical form (ascending, disjoint, never adjacent).
    fn normalize(mut ranges: Vec<(u32, u32)>) -> Self {
        ranges.retain(|&(start, end)| start <= end && start <= MAX_SCALAR);
        for range in &mut ranges {
            range.1 = range.1.min(MAX_SCALAR);
        }
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        Self { ranges: merged }
    }

    fn from_ranges(ranges: &[(u32, u32)]) -> Self {
        Self::normalize(ranges.to_vec())
    }

    /// Every scalar whose general category is in `mask`.
    fn from_categories(mask: u32) -> Self {
        let ranges: Vec<(u32, u32)> = CATEGORY_RANGES
            .iter()
            .filter(|&&(_, _, code)| mask & cat(code) != 0)
            .map(|&(start, end, _)| (start, end))
            .collect();
        Self::normalize(ranges)
    }

    /// The set of the scalars in `text`, which is what
    /// `+characterSetWithCharactersInString:` builds.
    fn from_characters(text: &str) -> Self {
        Self::normalize(text.chars().map(|c| (c as u32, c as u32)).collect())
    }

    /// The scalars of an `NSRange`, clipped to the Unicode range the way a
    /// range past the end of the character space cannot name characters.
    fn from_range(location: u64, length: u64) -> Self {
        if length == 0 || location > u64::from(MAX_SCALAR) {
            return Self::default();
        }
        let start = location as u32;
        let end = location
            .saturating_add(length - 1)
            .min(u64::from(MAX_SCALAR)) as u32;
        Self {
            ranges: vec![(start, end)],
        }
    }

    fn contains(&self, scalar: u32) -> bool {
        self.ranges
            .binary_search_by(|&(start, end)| {
                if end < scalar {
                    Ordering::Less
                } else if start > scalar {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                }
            })
            .is_ok()
    }

    /// The complement over the whole scalar range.
    fn inverted(&self) -> Self {
        let mut ranges = Vec::with_capacity(self.ranges.len() + 1);
        let mut next = 0u32;
        for &(start, end) in &self.ranges {
            if start > next {
                ranges.push((next, start - 1));
            }
            next = end.saturating_add(1);
        }
        if next <= MAX_SCALAR {
            ranges.push((next, MAX_SCALAR));
        }
        Self { ranges }
    }

    fn invert(&mut self) {
        *self = self.inverted();
    }

    fn union_with(&mut self, other: &Self) {
        let mut ranges = self.ranges.clone();
        ranges.extend_from_slice(&other.ranges);
        self.ranges = Self::normalize(ranges).ranges;
    }

    fn intersect(&mut self, other: &Self) {
        let mut ranges = Vec::new();
        let (mut left, mut right) = (0usize, 0usize);
        while left < self.ranges.len() && right < other.ranges.len() {
            let (left_start, left_end) = self.ranges[left];
            let (right_start, right_end) = other.ranges[right];
            let start = left_start.max(right_start);
            let end = left_end.min(right_end);
            if start <= end {
                ranges.push((start, end));
            }
            if left_end < right_end {
                left += 1;
            } else {
                right += 1;
            }
        }
        self.ranges = ranges;
    }

    /// Removes the scalars of `other` without going through the complement, so
    /// a removal never touches the unassigned parts of the scalar space.
    fn subtract(&mut self, other: &Self) {
        let mut ranges = Vec::new();
        for &(start, end) in &self.ranges {
            let mut cursor = start;
            for &(other_start, other_end) in &other.ranges {
                if other_end < cursor {
                    continue;
                }
                if other_start > end {
                    break;
                }
                if other_start > cursor {
                    ranges.push((cursor, other_start - 1));
                }
                if other_end >= end {
                    // The removal reaches the end of this range: nothing of it
                    // survives past `end`, so leave the cursor past it.
                    cursor = end + 1;
                    break;
                }
                cursor = other_end + 1;
            }
            if cursor <= end {
                ranges.push((cursor, end));
            }
        }
        self.ranges = ranges;
    }

    fn remove_range(&mut self, start: u32, end: u32) {
        self.subtract(&Self {
            ranges: vec![(start, end)],
        });
    }

    /// True when every scalar of `other` is a member. Ranges are maximal, so a
    /// covered range cannot straddle two of the receiver's ranges.
    fn is_superset_of(&self, other: &Self) -> bool {
        other.ranges.iter().all(|&(start, end)| {
            let index = self
                .ranges
                .partition_point(|&(range_start, _)| range_start <= start);
            index > 0 && end <= self.ranges[index - 1].1
        })
    }

    /// True when any scalar in `start..=end` is a member.
    fn any_in(&self, start: u32, end: u32) -> bool {
        self.ranges
            .iter()
            .any(|&(range_start, range_end)| range_start <= end && start <= range_end)
    }

    /// The number of member scalars.
    fn count(&self) -> u64 {
        self.ranges
            .iter()
            .map(|&(start, end)| u64::from(end - start) + 1)
            .sum()
    }
}

/// The standard sets `NSCharacterSet` vends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standard {
    Whitespace,
    WhitespaceAndNewline,
    Newline,
    Letter,
    UppercaseLetter,
    LowercaseLetter,
    CapitalizedLetter,
    Alphanumeric,
    DecimalDigit,
    Punctuation,
    Symbol,
    Control,
    Illegal,
}

impl Standard {
    /// The class selector that vends this set.
    fn selector(self) -> &'static str {
        match self {
            Self::Whitespace => "whitespaceCharacterSet",
            Self::WhitespaceAndNewline => "whitespaceAndNewlineCharacterSet",
            Self::Newline => "newlineCharacterSet",
            Self::Letter => "letterCharacterSet",
            Self::UppercaseLetter => "uppercaseLetterCharacterSet",
            Self::LowercaseLetter => "lowercaseLetterCharacterSet",
            Self::CapitalizedLetter => "capitalizedLetterCharacterSet",
            Self::Alphanumeric => "alphanumericCharacterSet",
            Self::DecimalDigit => "decimalDigitCharacterSet",
            Self::Punctuation => "punctuationCharacterSet",
            Self::Symbol => "symbolCharacterSet",
            Self::Control => "controlCharacterSet",
            Self::Illegal => "illegalCharacterSet",
        }
    }

    fn from_selector(selector: &str) -> Option<Self> {
        Some(match selector {
            "whitespaceCharacterSet" => Self::Whitespace,
            "whitespaceAndNewlineCharacterSet" => Self::WhitespaceAndNewline,
            "newlineCharacterSet" => Self::Newline,
            "letterCharacterSet" => Self::Letter,
            "uppercaseLetterCharacterSet" => Self::UppercaseLetter,
            "lowercaseLetterCharacterSet" => Self::LowercaseLetter,
            "capitalizedLetterCharacterSet" => Self::CapitalizedLetter,
            "alphanumericCharacterSet" => Self::Alphanumeric,
            "decimalDigitCharacterSet" => Self::DecimalDigit,
            "punctuationCharacterSet" => Self::Punctuation,
            "symbolCharacterSet" => Self::Symbol,
            "controlCharacterSet" => Self::Control,
            "illegalCharacterSet" => Self::Illegal,
            _ => return None,
        })
    }

    /// The documented membership of this set.
    fn set(self) -> ScalarSet {
        match self {
            Self::Whitespace => {
                let mut set = ScalarSet::from_categories(cat(CAT_ZS));
                set.union_with(&ScalarSet::from_ranges(TAB_RANGE));
                set
            }
            Self::WhitespaceAndNewline => {
                // `Z*` already carries U+2028 and U+2029, so only the C0 range
                // and U+0085 are added.
                let mut set = ScalarSet::from_categories(SEPARATOR_GROUPS);
                set.union_with(&ScalarSet::from_ranges(&[
                    (0x000A, 0x000D),
                    (0x0085, 0x0085),
                ]));
                set
            }
            Self::Newline => ScalarSet::from_ranges(NEWLINE_RANGES),
            Self::Letter => ScalarSet::from_categories(LETTER_GROUPS),
            Self::UppercaseLetter => ScalarSet::from_categories(cat(CAT_LU) | cat(CAT_LT)),
            Self::LowercaseLetter => ScalarSet::from_categories(cat(CAT_LL)),
            Self::CapitalizedLetter => ScalarSet::from_categories(cat(CAT_LT)),
            Self::Alphanumeric => ScalarSet::from_categories(LETTER_GROUPS | NUMBER_GROUPS),
            Self::DecimalDigit => ScalarSet::from_categories(cat(CAT_ND)),
            Self::Punctuation => ScalarSet::from_categories(PUNCTUATION_GROUPS),
            Self::Symbol => ScalarSet::from_categories(SYMBOL_GROUPS),
            Self::Control => ScalarSet::from_categories(CONTROL_GROUPS),
            Self::Illegal => ScalarSet::from_ranges(&noncharacter_ranges()),
        }
    }
}

/// The Unicode noncharacters: `U+FDD0`–`U+FDEF` and the last two scalars of
/// every plane. `0x1FFFE` style decimals keep the table in range.
fn noncharacter_ranges() -> Vec<(u32, u32)> {
    let mut ranges = vec![(0xFDD0, 0xFDEF)];
    for plane in 0..=16u32 {
        ranges.push((plane << 16 | 0xFFFE, plane << 16 | 0xFFFF));
    }
    ranges
}

#[cfg(test)]
mod model_tests {
    use super::*;

    fn standard(set: Standard) -> ScalarSet {
        set.set()
    }

    #[test]
    fn whitespace_and_newline_sets_match_the_documented_categories() {
        let whitespace = standard(Standard::Whitespace);
        assert!(whitespace.contains(0x0020)); // SPACE, Zs
        assert!(whitespace.contains(0x0009)); // CHARACTER TABULATION
        assert!(whitespace.contains(0x00A0)); // NO-BREAK SPACE, Zs
        assert!(whitespace.contains(0x3000)); // IDEOGRAPHIC SPACE, Zs
        assert!(!whitespace.contains(0x000A)); // newline is not in Zs
        assert!(!whitespace.contains(0x000B)); // nor is the line tabulation

        let both = standard(Standard::WhitespaceAndNewline);
        assert!(both.contains(0x000A));
        assert!(both.contains(0x000D));
        assert!(both.contains(0x0085)); // NEXT LINE
        assert!(both.contains(0x2028)); // LINE SEPARATOR, Zl
        assert!(both.contains(0x2029)); // PARAGRAPH SEPARATOR, Zp

        let newline = standard(Standard::Newline);
        assert!(newline.contains(0x000B)); // VT is inside U+000A..U+000D
        assert!(newline.contains(0x2029));
        assert!(!newline.contains(0x0020));
    }

    #[test]
    fn letter_sets_follow_the_documented_general_categories() {
        let letters = standard(Standard::Letter);
        assert!(letters.contains('A' as u32));
        assert!(letters.contains('é' as u32));
        assert!(letters.contains(0x4E2D)); // CJK ideograph, Lo
        assert!(letters.contains(0x0301)); // COMBINING ACUTE, Mn (L* & M*)
        assert!(!letters.contains('0' as u32));
        assert!(!letters.contains('!' as u32));

        let uppercase = standard(Standard::UppercaseLetter);
        assert!(uppercase.contains('A' as u32));
        assert!(uppercase.contains(0x01C5)); // LATIN CAPITAL D WITH SMALL Z, Lt
        assert!(!uppercase.contains('a' as u32));

        let lowercase = standard(Standard::LowercaseLetter);
        assert!(lowercase.contains('a' as u32));
        assert!(!lowercase.contains('A' as u32));

        let capitalized = standard(Standard::CapitalizedLetter);
        assert!(capitalized.contains(0x01C5));
        assert!(!capitalized.contains('A' as u32));
        assert_eq!(capitalized.count(), 31); // Unicode 18.0.0 has 31 Lt scalars
    }

    #[test]
    fn numeric_sets_separate_decimal_digits_from_other_numbers() {
        let digits = standard(Standard::DecimalDigit);
        assert!(digits.contains('7' as u32));
        assert!(digits.contains(0x0666)); // ARABIC-INDIC DIGIT SIX, Nd
        assert!(digits.contains(0x1D7CE)); // MATHEMATICAL BOLD DIGIT ZERO, Nd
        assert!(!digits.contains(0x00BD)); // VULGAR FRACTION ONE HALF, No
        assert!(!digits.contains(0x216B)); // ROMAN NUMERAL TWELVE, Nl

        let alphanumeric = standard(Standard::Alphanumeric);
        assert!(alphanumeric.contains('7' as u32));
        assert!(alphanumeric.contains(0x00BD)); // N* is part of alphanumerics
        assert!(alphanumeric.contains(0x216B));
        assert!(!alphanumeric.contains('!' as u32));
        assert!(alphanumeric.count() > standard(Standard::Letter).count());
    }

    #[test]
    fn punctuation_symbol_and_control_sets_use_their_categories() {
        let punctuation = standard(Standard::Punctuation);
        assert!(punctuation.contains('!' as u32)); // Po
        assert!(punctuation.contains('(' as u32)); // Ps
        assert!(punctuation.contains(0x3002)); // IDEOGRAPHIC FULL STOP, Po
        assert!(!punctuation.contains('$' as u32)); // currency symbol, Sc

        let symbol = standard(Standard::Symbol);
        assert!(symbol.contains('$' as u32));
        assert!(symbol.contains(0x20AC)); // EURO SIGN, Sc
        assert!(symbol.contains('+' as u32)); // Sm
        assert!(!symbol.contains('!' as u32));

        let control = standard(Standard::Control);
        assert!(control.contains(0x0000)); // Cc
        assert!(control.contains(0x007F)); // Cc
        assert!(control.contains(0x00AD)); // SOFT HYPHEN, Cf
        assert!(!control.contains(' ' as u32));
    }

    #[test]
    fn illegal_set_holds_exactly_the_noncharacters() {
        let illegal = standard(Standard::Illegal);
        assert!(illegal.contains(0xFDD0));
        assert!(illegal.contains(0xFDEF));
        assert!(illegal.contains(0xFFFE));
        assert!(illegal.contains(0x10FFFF));
        assert!(!illegal.contains(0x0041));
        // U+FDD0..U+FDEF is 32 scalars; every one of the 17 planes adds two.
        assert_eq!(illegal.count(), 32 + 17 * 2);
    }

    #[test]
    fn inversion_is_a_range_complement() {
        let whitespace = standard(Standard::Whitespace);
        let inverted = whitespace.inverted();
        assert!(!inverted.contains(0x0020));
        assert!(inverted.contains('A' as u32));
        assert!(inverted.contains(0x10FFFF));
        assert_eq!(
            inverted.count() + whitespace.count(),
            u64::from(MAX_SCALAR) + 1
        );
        assert_eq!(inverted.inverted(), whitespace);
    }

    #[test]
    fn union_intersection_and_subtraction_keep_canonical_ranges() {
        let mut set = ScalarSet::from_characters("abc");
        set.union_with(&ScalarSet::from_ranges(&[(0x0063, 0x0064)])); // c..d
        assert!(set.contains('a' as u32));
        assert!(set.contains('d' as u32));
        assert_eq!(set.count(), 4);
        // Adjacent ranges merge, so a..d is one range.
        assert_eq!(set.ranges, vec![(0x61, 0x64)]);

        set.remove_range(0x62, 0x63);
        assert!(set.contains('a' as u32));
        assert!(!set.contains('b' as u32));
        assert!(set.contains('d' as u32));

        let mut left = ScalarSet::from_ranges(&[(0x10, 0x20), (0x30, 0x40)]);
        left.intersect(&ScalarSet::from_ranges(&[(0x18, 0x38)]));
        assert_eq!(left.ranges, vec![(0x18, 0x20), (0x30, 0x38)]);

        let mut removed = ScalarSet::from_ranges(&[(0x00, 0x0F)]);
        removed.subtract(&ScalarSet::from_ranges(&[(0x04, 0x06), (0x0F, 0x0F)]));
        assert_eq!(removed.ranges, vec![(0x00, 0x03), (0x07, 0x0E)]);
    }

    #[test]
    fn superset_and_plane_queries_agree_with_membership() {
        let alphanumeric = standard(Standard::Alphanumeric);
        let letters = standard(Standard::Letter);
        assert!(alphanumeric.is_superset_of(&letters));
        assert!(!letters.is_superset_of(&alphanumeric));
        assert!(alphanumeric.is_superset_of(&ScalarSet::from_characters("a0")));

        let digits = standard(Standard::DecimalDigit);
        // Plane 1 holds the mathematical digit blocks; plane 2 holds none.
        assert!(digits.any_in(0x1_0000, 0x1_FFFF));
        assert!(!digits.any_in(0x2_0000, 0x2_FFFF));
    }

    #[test]
    fn character_set_with_range_clips_to_the_scalar_space() {
        let set = ScalarSet::from_range(0x0041, 3);
        assert_eq!(set.ranges, vec![(0x0041, 0x0043)]);
        assert_eq!(ScalarSet::from_range(0x0041, 0).count(), 0);
        assert_eq!(
            ScalarSet::from_range(u64::from(MAX_SCALAR) + 5, 2).count(),
            0
        );
        let clipped = ScalarSet::from_range(u64::from(MAX_SCALAR) - 1, 100);
        assert_eq!(clipped.ranges, vec![(MAX_SCALAR - 1, MAX_SCALAR)]);
    }
}

// ---- framework glue ----
// Everything below talks to the ObjC runtime; the model above is independent.

use super::*;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use wineglass_objc::missing::MissingApiLog;

/// The immutable class this model answers for.
const CLASS: &str = "NSCharacterSet";
/// The mutable subclass, whose edit selectors change the receiver in place.
const MUTABLE_CLASS: &str = "NSMutableCharacterSet";
/// Ranked missing-API entries echoed per first sighting of a selector.
const MISSING_SUMMARY_TOP: usize = 4;

/// URL character sets Apple vends from CFURL; they are not general categories
/// and are not modelled here, so they answer nil and are recorded as missing.
const URL_ALLOWED_SELECTORS: &[&str] = &[
    "URLUserAllowedCharacterSet",
    "URLPasswordAllowedCharacterSet",
    "URLHostAllowedCharacterSet",
    "URLPathAllowedCharacterSet",
    "URLQueryAllowedCharacterSet",
    "URLFragmentAllowedCharacterSet",
];

/// Live sets plus the standard singletons.
#[derive(Default)]
struct Registry {
    /// Object handle -> membership.
    sets: HashMap<u64, ScalarSet>,
    /// Standard selector -> the object Apple would answer again and again.
    standards: HashMap<&'static str, u64>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

pub(super) fn reset() {
    let mut reg = registry().lock().unwrap_or_else(|p| p.into_inner());
    reg.sets.clear();
    reg.standards.clear();
}

fn missing_log() -> &'static Mutex<MissingApiLog> {
    static LOG: OnceLock<Mutex<MissingApiLog>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(MissingApiLog::new()))
}

/// Records a selector this model does not answer and, on first sighting, emits
/// the ranked missing-API line the runtime uses everywhere else.
fn note_missing(class: Option<&str>, sel: &str, is_class_method: bool, a: &StubArgs) {
    let mut log = missing_log().lock().unwrap_or_else(|p| p.into_inner());
    let first = log.record_selector(class, sel, is_class_method, a.on_main_thread, a.call_site);
    if first {
        let summary = log.summary(MISSING_SUMMARY_TOP).replace('\n', " | ");
        eprintln!("[wineglass:missing-api] {summary}");
    }
}

/// Registers `set` as a live object and answers its handle.
fn store(g: &mut FrameworkState, set: ScalarSet, mutable: bool) -> u64 {
    let class = if mutable { MUTABLE_CLASS } else { CLASS };
    let handle = g.objc.alloc_object(class);
    registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .sets
        .insert(handle, set);
    handle
}

/// The set behind `object`, or `None` when the object is not one of ours (an
/// `alloc`ed instance, or a handle from another model).
fn set_of(object: u64, class: Option<&str>) -> Option<ScalarSet> {
    match class {
        Some(CLASS) | Some(MUTABLE_CLASS) => {}
        _ => return None,
    }
    registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .sets
        .get(&object)
        .cloned()
}

/// Answers a standard set object. Apple's immutable standard sets are shared
/// instances, so the same selector answers the same object every time; the
/// mutable class answers a fresh set, since the caller may edit it.
fn standard_object(g: &mut FrameworkState, kind: Standard, mutable: bool) -> u64 {
    if !mutable {
        let cached = registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .standards
            .get(kind.selector())
            .copied();
        if let Some(handle) = cached {
            return handle;
        }
    }
    let handle = store(g, kind.set(), mutable);
    if !mutable {
        registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .standards
            .insert(kind.selector(), handle);
    }
    handle
}

/// Applies `edit` to a live set; false when the handle is not one of ours.
fn edit(object: u64, edit: impl FnOnce(&mut ScalarSet)) -> bool {
    let mut registry = registry().lock().unwrap_or_else(|p| p.into_inner());
    match registry.sets.get_mut(&object) {
        Some(set) => {
            edit(set);
            true
        }
        None => false,
    }
}

/// The argument of an `NSRange` parameter: `location` then `length`.
fn range_args(a: &StubArgs) -> (u64, u64) {
    (a.args[2], a.args[3])
}

/// Class-side `NSCharacterSet` / `NSMutableCharacterSet` selectors.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    if class != CLASS && class != MUTABLE_CLASS {
        return None;
    }
    let mutable = class == MUTABLE_CLASS;
    if let Some(kind) = Standard::from_selector(sel) {
        return Some(StubOutcome::Return(standard_object(g, kind, mutable)));
    }
    match sel {
        "characterSetWithCharactersInString:" => {
            let text = g.resolve_string_arg(a.args[2], mem);
            Some(StubOutcome::Return(store(
                g,
                ScalarSet::from_characters(&text),
                mutable,
            )))
        }
        "characterSetWithRange:" => {
            let (location, length) = range_args(a);
            Some(StubOutcome::Return(store(
                g,
                ScalarSet::from_range(location, length),
                mutable,
            )))
        }
        "characterSetWithBitmapRepresentation:" => {
            note_missing(Some(class), sel, true, a);
            Some(StubOutcome::Return(0))
        }
        _ if URL_ALLOWED_SELECTORS.contains(&sel) => {
            note_missing(Some(class), sel, true, a);
            Some(StubOutcome::Return(0))
        }
        // Allocation and the generic `NSObject` class protocol stay with the
        // runtime's own handling.
        "alloc"
        | "allocWithZone:"
        | "new"
        | "class"
        | "description"
        | "instancesRespondToSelector:"
        | "respondsToSelector:" => None,
        _ => {
            note_missing(Some(class), sel, true, a);
            None
        }
    }
}

/// Instance-side selectors for both classes.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(receiver).map(str::to_string)?;
    if class != CLASS && class != MUTABLE_CLASS {
        return None;
    }
    let mutable = class == MUTABLE_CLASS;
    let set = set_of(receiver, Some(&class))?;
    if mutable {
        if let Some(outcome) = mutable_message(g, receiver, sel, a, mem) {
            return Some(outcome);
        }
    }
    let value = match sel {
        // A `unichar` argument is UTF-16; a surrogate half is not a scalar and
        // is never a member of these sets.
        "characterIsMember:" => u64::from(set.contains(a.args[2] as u16 as u32)),
        "longCharacterIsMember:" => u64::from(set.contains(a.args[2] as u32)),
        "hasMemberInPlane:" => {
            let plane = (a.args[2] & 0xFF) as u32;
            let base = plane << 16;
            u64::from(base <= MAX_SCALAR && set.any_in(base, base | 0xFFFF))
        }
        "isSupersetOfSet:" => {
            let other = a.args[2];
            let other_class = g.objc.object_class(other).map(str::to_string);
            let superset = set_of(other, other_class.as_deref())
                .is_some_and(|other| set.is_superset_of(&other));
            u64::from(superset)
        }
        "isEqual:" => {
            let other = a.args[2];
            let other_class = g.objc.object_class(other).map(str::to_string);
            let equal = set_of(other, other_class.as_deref()) == Some(set.clone());
            u64::from(equal)
        }
        "invertedSet" => return Some(StubOutcome::Return(store(g, set.inverted(), false))),
        "mutableCopy" => return Some(StubOutcome::Return(store(g, set, true))),
        // `-copy` on an immutable set answers itself; on the mutable subclass it
        // answers an immutable set with the same membership.
        "copy" => {
            if mutable {
                return Some(StubOutcome::Return(store(g, set, false)));
            }
            receiver
        }
        "bitmapRepresentation" => {
            note_missing(Some(&class), sel, false, a);
            return Some(StubOutcome::Return(0));
        }
        _ => {
            note_missing(Some(&class), sel, false, a);
            return None;
        }
    };
    Some(StubOutcome::Return(value))
}

/// The `NSMutableCharacterSet` edits. Answers `None` for any other selector so
/// the shared instance path can answer it.
fn mutable_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> Option<StubOutcome> {
    let outcome = match sel {
        "addCharactersInString:" => {
            let text = g.resolve_string_arg(a.args[2], mem);
            edit(receiver, |set| {
                set.union_with(&ScalarSet::from_characters(&text))
            });
            Some(StubOutcome::Return(0))
        }
        "removeCharactersInString:" => {
            let text = g.resolve_string_arg(a.args[2], mem);
            edit(receiver, |set| {
                set.subtract(&ScalarSet::from_characters(&text))
            });
            Some(StubOutcome::Return(0))
        }
        "addCharactersInRange:" => {
            let (location, length) = range_args(a);
            let range = ScalarSet::from_range(location, length);
            edit(receiver, |set| set.union_with(&range));
            Some(StubOutcome::Return(0))
        }
        "removeCharactersInRange:" => {
            let (location, length) = range_args(a);
            let range = ScalarSet::from_range(location, length);
            edit(receiver, |set| set.subtract(&range));
            Some(StubOutcome::Return(0))
        }
        "formUnionWithCharacterSet:" => {
            let other = a.args[2];
            let other_class = g.objc.object_class(other).map(str::to_string);
            if let Some(other) = set_of(other, other_class.as_deref()) {
                edit(receiver, |set| set.union_with(&other));
            }
            Some(StubOutcome::Return(0))
        }
        "formIntersectionWithCharacterSet:" => {
            let other = a.args[2];
            let other_class = g.objc.object_class(other).map(str::to_string);
            if let Some(other) = set_of(other, other_class.as_deref()) {
                edit(receiver, |set| set.intersect(&other));
            }
            Some(StubOutcome::Return(0))
        }
        "invert" => {
            edit(receiver, ScalarSet::invert);
            Some(StubOutcome::Return(0))
        }
        _ => None,
    };
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        static GUARD: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let guard = GUARD
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Handle counters restart per FrameworkState, so a previous test's
        // registry entries would alias this test's fresh handles.
        reset();
        guard
    }

    fn args(a2: u64, a3: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, a2, a3, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn returned(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    fn factory(g: &mut FrameworkState, sel: &str) -> u64 {
        let mut mem = GuestMemory::new();
        returned(class_message(g, CLASS, sel, &args(0, 0), &mut mem))
    }

    fn member(g: &mut FrameworkState, object: u64, scalar: u32) -> bool {
        let mut mem = GuestMemory::new();
        returned(instance_message(
            g,
            object,
            "characterIsMember:",
            &args(u64::from(scalar), 0),
            &mut mem,
        )) != 0
    }

    #[test]
    fn standard_factories_answer_shared_immutable_objects() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let whitespace = factory(&mut g, "whitespaceCharacterSet");
        assert_ne!(whitespace, 0);
        assert_eq!(g.objc.object_class(whitespace), Some(CLASS));
        assert!(member(&mut g, whitespace, u32::from(b' ')));
        assert!(!member(&mut g, whitespace, u32::from(b'a')));
        // Apple vends the same instance each time.
        assert_eq!(factory(&mut g, "whitespaceCharacterSet"), whitespace);
        // The mutable class answers a separate, editable set.
        let mutable = returned(class_message(
            &mut g,
            MUTABLE_CLASS,
            "whitespaceCharacterSet",
            &args(0, 0),
            &mut GuestMemory::new(),
        ));
        assert_eq!(g.objc.object_class(mutable), Some(MUTABLE_CLASS));
        assert_ne!(mutable, whitespace);
        assert!(member(&mut g, mutable, u32::from(b' ')));
    }

    #[test]
    fn characters_in_string_builds_exactly_those_scalars() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let source = 0x7000;
        g.strings.insert(source, "aé\n".to_string());
        let mut mem = GuestMemory::new();
        let set = returned(class_message(
            &mut g,
            CLASS,
            "characterSetWithCharactersInString:",
            &args(source, 0),
            &mut mem,
        ));
        assert!(member(&mut g, set, u32::from(b'a')));
        assert!(member(&mut g, set, 0x00E9));
        assert!(member(&mut g, set, u32::from(b'\n')));
        assert!(!member(&mut g, set, u32::from(b'b')));
        assert_eq!(set_of(set, Some(CLASS)).map(|s| s.count()), Some(3));
    }

    #[test]
    fn range_factory_and_inverted_set() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let set = returned(class_message(
            &mut g,
            CLASS,
            "characterSetWithRange:",
            &args(u64::from(b'0'), 10),
            &mut mem,
        ));
        assert!(member(&mut g, set, u32::from(b'5')));
        assert!(!member(&mut g, set, u32::from(b'A')));

        let inverted = returned(instance_message(
            &mut g,
            set,
            "invertedSet",
            &args(0, 0),
            &mut mem,
        ));
        assert_ne!(inverted, set);
        assert_eq!(g.objc.object_class(inverted), Some(CLASS));
        assert!(!member(&mut g, inverted, u32::from(b'5')));
        assert!(member(&mut g, inverted, u32::from(b'A')));
    }

    #[test]
    fn mutable_set_edits_change_its_membership_in_place() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let set = returned(class_message(
            &mut g,
            MUTABLE_CLASS,
            "characterSetWithCharactersInString:",
            &args(0, 0),
            &mut mem,
        ));
        let source = 0x7100;
        g.strings.insert(source, "abc".to_string());
        returned(instance_message(
            &mut g,
            set,
            "addCharactersInString:",
            &args(source, 0),
            &mut mem,
        ));
        assert!(member(&mut g, set, u32::from(b'a')));
        assert!(member(&mut g, set, u32::from(b'c')));

        g.strings.insert(source, "b".to_string());
        returned(instance_message(
            &mut g,
            set,
            "removeCharactersInString:",
            &args(source, 0),
            &mut mem,
        ));
        assert!(member(&mut g, set, u32::from(b'a')));
        assert!(!member(&mut g, set, u32::from(b'b')));

        returned(instance_message(
            &mut g,
            set,
            "addCharactersInRange:",
            &args(0x30, 2),
            &mut mem,
        ));
        assert!(member(&mut g, set, u32::from(b'0')));
        assert!(member(&mut g, set, u32::from(b'1')));
        assert!(!member(&mut g, set, u32::from(b'2')));

        returned(instance_message(
            &mut g,
            set,
            "removeCharactersInRange:",
            &args(0x30, 1),
            &mut mem,
        ));
        assert!(!member(&mut g, set, u32::from(b'0')));
        assert!(member(&mut g, set, u32::from(b'1')));

        returned(instance_message(
            &mut g,
            set,
            "invert",
            &args(0, 0),
            &mut mem,
        ));
        assert!(!member(&mut g, set, u32::from(b'a')));
        assert!(member(&mut g, set, u32::from(b'z')));
    }

    #[test]
    fn form_union_and_intersection_with_another_set() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let digits = factory(&mut g, "decimalDigitCharacterSet");
        let letters = factory(&mut g, "letterCharacterSet");
        let union = returned(instance_message(
            &mut g,
            digits,
            "mutableCopy",
            &args(0, 0),
            &mut mem,
        ));
        assert_eq!(g.objc.object_class(union), Some(MUTABLE_CLASS));
        returned(instance_message(
            &mut g,
            union,
            "formUnionWithCharacterSet:",
            &args(letters, 0),
            &mut mem,
        ));
        assert!(member(&mut g, union, u32::from(b'5')));
        assert!(member(&mut g, union, u32::from(b'x')));

        let intersection = returned(instance_message(
            &mut g,
            digits,
            "mutableCopy",
            &args(0, 0),
            &mut mem,
        ));
        returned(instance_message(
            &mut g,
            intersection,
            "formIntersectionWithCharacterSet:",
            &args(letters, 0),
            &mut mem,
        ));
        assert!(!member(&mut g, intersection, u32::from(b'5')));
        assert!(!member(&mut g, intersection, u32::from(b'x')));
    }

    #[test]
    fn superset_and_plane_queries_answer_from_the_documented_sets() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let alphanumeric = factory(&mut g, "alphanumericCharacterSet");
        let letters = factory(&mut g, "letterCharacterSet");
        let digits = factory(&mut g, "decimalDigitCharacterSet");
        assert_ne!(
            returned(instance_message(
                &mut g,
                alphanumeric,
                "isSupersetOfSet:",
                &args(letters, 0),
                &mut mem
            )),
            0
        );
        assert_ne!(
            returned(instance_message(
                &mut g,
                alphanumeric,
                "isSupersetOfSet:",
                &args(digits, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                digits,
                "isSupersetOfSet:",
                &args(letters, 0),
                &mut mem
            )),
            0
        );
        // Plane 1 holds mathematical alphanumeric digits, plane 2 holds none.
        assert_ne!(
            returned(instance_message(
                &mut g,
                digits,
                "hasMemberInPlane:",
                &args(1, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                digits,
                "hasMemberInPlane:",
                &args(2, 0),
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn long_character_member_answers_out_of_plane_scalars() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let digits = factory(&mut g, "decimalDigitCharacterSet");
        let mut mem = GuestMemory::new();
        assert_ne!(
            returned(instance_message(
                &mut g,
                digits,
                "longCharacterIsMember:",
                &args(0x1D7CE, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                digits,
                "longCharacterIsMember:",
                &args(0x00BD, 0),
                &mut mem
            )),
            0
        );
        // A unichar argument cannot name an astral scalar.
        assert_eq!(
            returned(instance_message(
                &mut g,
                digits,
                "characterIsMember:",
                &args(0x1D7CE, 0),
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn equality_compares_membership_not_identity() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        let a = factory(&mut g, "punctuationCharacterSet");
        let b = factory(&mut g, "punctuationCharacterSet");
        let other = factory(&mut g, "symbolCharacterSet");
        assert_eq!(a, b);
        assert_ne!(
            returned(instance_message(
                &mut g,
                a,
                "isEqual:",
                &args(b, 0),
                &mut mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                other,
                "isEqual:",
                &args(a, 0),
                &mut mem
            )),
            0
        );
    }

    #[test]
    fn unsupported_selectors_log_a_ranked_missing_api_line() {
        let _guard = test_guard();
        let mut g = FrameworkState::new();
        let mut mem = GuestMemory::new();
        assert_eq!(
            returned(class_message(
                &mut g,
                CLASS,
                "characterSetWithBitmapRepresentation:",
                &args(0x1234, 0),
                &mut mem,
            )),
            0
        );
        let set = factory(&mut g, "controlCharacterSet");
        assert_eq!(
            returned(instance_message(
                &mut g,
                set,
                "bitmapRepresentation",
                &args(0, 0),
                &mut mem
            )),
            0
        );
        let summary = missing_log()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary(MISSING_SUMMARY_TOP);
        assert!(
            summary.contains("NSCharacterSet characterSetWithBitmapRepresentation:"),
            "ranked summary missing the class selector: {summary}"
        );
        assert!(
            summary.contains("NSCharacterSet bitmapRepresentation"),
            "ranked summary missing the instance selector: {summary}"
        );
        // Ranked lines carry the impact accounting, not just a name.
        assert!(
            summary.contains("impact="),
            "ranked summary missing impact: {summary}"
        );
    }
}
