//! `UIContentSizeCategory`: the twelve documented dynamic-type categories, their
//! canonical raw string values, ordering, accessibility classification and the
//! change notification.
//!
//! Guests do not compare category strings by eye: they compare the raw values
//! the OS hands them, and many titles hard-code those exact strings in tables.
//! So the constants here are the real raw values, not invented names:
//! `UICTContentSizeCategoryXS` … `UICTContentSizeCategoryXXXL` for the standard
//! sizes and `UICTContentSizeCategoryAccessibilityM` …
//! `UICTContentSizeCategoryAccessibilityXXXL` for the accessibility sizes.
//!
//! Documented behaviour implemented:
//! * `UIContentSizeCategoryCompareToCategory` orders two categories, including
//!   across the standard/accessibility boundary, where every accessibility size
//!   sorts above every standard size. `NSComparisonResult` values are used
//!   verbatim (-1 ordered ascending, 0 same, 1 ordered descending).
//! * `UIContentSizeCategoryIsAccessibilityCategory` (and the matching
//!   `isAccessibilityCategory` property) is true for accessibility Medium,
//!   Large, ExtraLarge, ExtraExtraLarge and ExtraExtraExtraLarge, and false for
//!   the other values.
//! * `UIContentSizeCategoryDidChangeNotification` is posted when the preferred
//!   content size category actually changes, with the new value under
//!   `UIContentSizeCategoryNewValueKey` in `userInfo`.
//!
//! Unrecognised raw strings are never guessed at: ordering against them returns
//! `None`, accessibility classification returns false, and the host records a
//! ranked missing-API line so a title that depends on an unknown category shows
//! up in the log instead of being silently mis-ordered.
#![allow(dead_code)]

/// `UICTContentSizeCategoryXS`.
pub const EXTRA_SMALL: &str = "UICTContentSizeCategoryXS";
/// `UICTContentSizeCategoryS`.
pub const SMALL: &str = "UICTContentSizeCategoryS";
/// `UICTContentSizeCategoryM`.
pub const MEDIUM: &str = "UICTContentSizeCategoryM";
/// `UICTContentSizeCategoryL`. The system default.
pub const LARGE: &str = "UICTContentSizeCategoryL";
/// `UICTContentSizeCategoryXL`.
pub const EXTRA_LARGE: &str = "UICTContentSizeCategoryXL";
/// `UICTContentSizeCategoryXXL`.
pub const EXTRA_EXTRA_LARGE: &str = "UICTContentSizeCategoryXXL";
/// `UICTContentSizeCategoryXXXL`.
pub const EXTRA_EXTRA_EXTRA_LARGE: &str = "UICTContentSizeCategoryXXXL";
/// `UICTContentSizeCategoryAccessibilityM`.
pub const ACCESSIBILITY_MEDIUM: &str = "UICTContentSizeCategoryAccessibilityM";
/// `UICTContentSizeCategoryAccessibilityL`.
pub const ACCESSIBILITY_LARGE: &str = "UICTContentSizeCategoryAccessibilityL";
/// `UICTContentSizeCategoryAccessibilityXL`.
pub const ACCESSIBILITY_EXTRA_LARGE: &str = "UICTContentSizeCategoryAccessibilityXL";
/// `UICTContentSizeCategoryAccessibilityXXL`.
pub const ACCESSIBILITY_EXTRA_EXTRA_LARGE: &str = "UICTContentSizeCategoryAccessibilityXXL";
/// `UICTContentSizeCategoryAccessibilityXXXL`.
pub const ACCESSIBILITY_EXTRA_EXTRA_EXTRA_LARGE: &str = "UICTContentSizeCategoryAccessibilityXXXL";

/// `UIContentSizeCategoryDidChangeNotification`, the notification name guests
/// register with `NSNotificationCenter`.
pub const DID_CHANGE_NOTIFICATION: &str = "UIContentSizeCategoryDidChangeNotification";
/// `UIContentSizeCategoryNewValueKey`, the `userInfo` key carrying the new
/// category as an `NSString`.
pub const NEW_VALUE_USER_INFO_KEY: &str = "UIContentSizeCategoryNewValueKey";

/// `NSOrderedAscending`.
pub const ORDERED_ASCENDING: i32 = -1;
/// `NSOrderedSame`.
pub const ORDERED_SAME: i32 = 0;
/// `NSOrderedDescending`.
pub const ORDERED_DESCENDING: i32 = 1;

/// All twelve categories in documented order, smallest first. Every
/// accessibility size sorts above every standard size.
pub const ALL: [&str; 12] = [
    EXTRA_SMALL,
    SMALL,
    MEDIUM,
    LARGE,
    EXTRA_LARGE,
    EXTRA_EXTRA_LARGE,
    EXTRA_EXTRA_EXTRA_LARGE,
    ACCESSIBILITY_MEDIUM,
    ACCESSIBILITY_LARGE,
    ACCESSIBILITY_EXTRA_LARGE,
    ACCESSIBILITY_EXTRA_EXTRA_LARGE,
    ACCESSIBILITY_EXTRA_EXTRA_EXTRA_LARGE,
];

const ACCESSIBILITY: [&str; 5] = [
    ACCESSIBILITY_MEDIUM,
    ACCESSIBILITY_LARGE,
    ACCESSIBILITY_EXTRA_LARGE,
    ACCESSIBILITY_EXTRA_EXTRA_LARGE,
    ACCESSIBILITY_EXTRA_EXTRA_EXTRA_LARGE,
];

/// Position of a recognised category in [`ALL`], i.e. its ordering rank.
pub fn rank(category: &str) -> Option<usize> {
    ALL.iter().position(|known| *known == category)
}

/// `UIContentSizeCategoryIsAccessibilityCategory`.
///
/// True only for the five accessibility sizes; false for the standard sizes and
/// for anything unrecognised, which is the documented "not an accessibility
/// category" answer rather than a guess.
pub fn is_accessibility_category(category: &str) -> bool {
    ACCESSIBILITY.contains(&category)
}

/// `UIContentSizeCategoryCompareToCategory` in `NSComparisonResult` terms.
///
/// Returns `None` when either side is not a recognised category: the real API
/// has an ordering for the strings it defines, and inventing one for arbitrary
/// guest strings would let a title take a branch the OS would never take.
pub fn compare_to_category(lhs: &str, rhs: &str) -> Option<i32> {
    let (left, right) = (rank(lhs)?, rank(rhs)?);
    Some(match left.cmp(&right) {
        std::cmp::Ordering::Less => ORDERED_ASCENDING,
        std::cmp::Ordering::Equal => ORDERED_SAME,
        std::cmp::Ordering::Greater => ORDERED_DESCENDING,
    })
}

/// The category the host reports as the user's preference, and the notification
/// that has to follow a real change.
#[derive(Debug)]
pub struct Preferred {
    current: String,
    missing: std::collections::HashMap<String, u64>,
}

/// What a change request did. `notification` is the `userInfo` pair the host must
/// deliver with [`DID_CHANGE_NOTIFICATION`] when it is present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub previous: String,
    pub current: String,
    pub notification: Option<(String, String)>,
    /// Ranked missing-API line when the new value is not a recognised
    /// category, so the host can log it. `None` for the twelve real ones.
    pub missing: Option<String>,
}

impl Default for Preferred {
    fn default() -> Self {
        // The system default preference is the Large category.
        Self {
            current: LARGE.to_string(),
            missing: std::collections::HashMap::new(),
        }
    }
}

impl Preferred {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> &str {
        &self.current
    }

    pub fn is_accessibility(&self) -> bool {
        is_accessibility_category(&self.current)
    }

    /// Apply a new preferred category.
    ///
    /// A notification is produced only when the value actually changes, because
    /// the documented trigger is the value of `preferredContentSizeCategory`
    /// changing; setting the same category again must not wake observers.
    pub fn set(&mut self, category: &str) -> Change {
        let previous = std::mem::replace(&mut self.current, category.to_string());
        let changed = previous != self.current;
        // Keep the value the host reported (never invent a category) but make an
        // unknown string visible in the ranked missing log.
        let missing = rank(category).is_none().then(|| {
            self.note_missing(&format!(
                "UIContentSizeCategory(unrecognised raw value {category})"
            ))
        });
        Change {
            notification: changed
                .then(|| (NEW_VALUE_USER_INFO_KEY.to_string(), self.current.clone())),
            previous,
            current: self.current.clone(),
            missing: missing.flatten(),
        }
    }

    /// Record one hit on an unrecognised category, ranked by call count.
    pub fn note_missing(&mut self, symbol: &str) -> Option<String> {
        let calls = {
            let entry = self.missing.entry(symbol.to_string()).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if calls != 1 && calls % 64 != 0 {
            return None;
        }
        let total: u64 = self.missing.values().copied().sum();
        let mut ranked: Vec<(&String, &u64)> = self.missing.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let rank = ranked
            .iter()
            .position(|(name, _)| name.as_str() == symbol)
            .map_or(0, |i| i + 1);
        Some(format!(
            "[UIContentSizeCategory:missing] rank={rank}/{} {symbol} calls={calls} impact={calls} total_unsupported_calls={total} default=unrecognised",
            ranked.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_values_match_the_documented_constants() {
        // A title that hard-codes these strings must see exactly these bytes.
        assert_eq!(EXTRA_SMALL, "UICTContentSizeCategoryXS");
        assert_eq!(SMALL, "UICTContentSizeCategoryS");
        assert_eq!(MEDIUM, "UICTContentSizeCategoryM");
        assert_eq!(LARGE, "UICTContentSizeCategoryL");
        assert_eq!(EXTRA_LARGE, "UICTContentSizeCategoryXL");
        assert_eq!(EXTRA_EXTRA_LARGE, "UICTContentSizeCategoryXXL");
        assert_eq!(EXTRA_EXTRA_EXTRA_LARGE, "UICTContentSizeCategoryXXXL");
        assert_eq!(
            ACCESSIBILITY_MEDIUM,
            "UICTContentSizeCategoryAccessibilityM"
        );
        assert_eq!(ACCESSIBILITY_LARGE, "UICTContentSizeCategoryAccessibilityL");
        assert_eq!(
            ACCESSIBILITY_EXTRA_LARGE,
            "UICTContentSizeCategoryAccessibilityXL"
        );
        assert_eq!(
            ACCESSIBILITY_EXTRA_EXTRA_LARGE,
            "UICTContentSizeCategoryAccessibilityXXL"
        );
        assert_eq!(
            ACCESSIBILITY_EXTRA_EXTRA_EXTRA_LARGE,
            "UICTContentSizeCategoryAccessibilityXXXL"
        );
        assert_eq!(
            DID_CHANGE_NOTIFICATION,
            "UIContentSizeCategoryDidChangeNotification"
        );
        assert_eq!(NEW_VALUE_USER_INFO_KEY, "UIContentSizeCategoryNewValueKey");
        assert_eq!(ALL.len(), 12);
        for (i, category) in ALL.iter().enumerate() {
            assert_eq!(rank(category), Some(i), "{category}");
        }
    }

    #[test]
    fn compare_orders_standard_then_accessibility_sizes() {
        // Every category compared with itself is equal.
        for category in ALL {
            assert_eq!(compare_to_category(category, category), Some(ORDERED_SAME));
        }
        // Strictly ascending along the documented order, including the jump
        // from XXXL to accessibility Medium.
        for pair in ALL.windows(2) {
            assert_eq!(
                compare_to_category(pair[0], pair[1]),
                Some(ORDERED_ASCENDING),
                "{} < {}",
                pair[0],
                pair[1]
            );
            assert_eq!(
                compare_to_category(pair[1], pair[0]),
                Some(ORDERED_DESCENDING),
                "{} > {}",
                pair[0],
                pair[1]
            );
        }
        // Accessibility sizes sort above every standard size.
        for accessibility in ACCESSIBILITY {
            for standard in &ALL[..7] {
                assert_eq!(
                    compare_to_category(accessibility, standard),
                    Some(ORDERED_DESCENDING)
                );
            }
        }
        // Unknown values are not ordered by guesswork.
        assert_eq!(
            compare_to_category("UICTContentSizeCategoryHuge", SMALL),
            None
        );
        assert_eq!(compare_to_category(SMALL, ""), None);
    }

    #[test]
    fn accessibility_classification_matches_the_documented_set() {
        for category in ACCESSIBILITY {
            assert!(is_accessibility_category(category), "{category}");
        }
        for category in &ALL[..7] {
            assert!(!is_accessibility_category(category), "{category}");
        }
        // Not a category at all: still not an accessibility category.
        assert!(!is_accessibility_category("com.example.nope"));
        assert!(!is_accessibility_category(""));
    }

    #[test]
    fn preference_defaults_to_large_and_notifies_only_on_real_change() {
        let mut preferred = Preferred::new();
        assert_eq!(preferred.current(), LARGE);
        assert!(!preferred.is_accessibility());

        // Same value again: no notification, because the value did not change.
        let unchanged = preferred.set(LARGE);
        assert_eq!(unchanged.notification, None);
        assert_eq!(unchanged.previous, LARGE);
        assert_eq!(unchanged.current, LARGE);

        // A real change notifies with the documented userInfo key and value.
        let changed = preferred.set(ACCESSIBILITY_EXTRA_LARGE);
        assert_eq!(
            changed.notification,
            Some((
                NEW_VALUE_USER_INFO_KEY.to_string(),
                ACCESSIBILITY_EXTRA_LARGE.to_string()
            ))
        );
        assert_eq!(changed.previous, LARGE);
        assert_eq!(preferred.current(), ACCESSIBILITY_EXTRA_LARGE);
        assert!(preferred.is_accessibility());
    }

    #[test]
    fn unrecognised_values_are_kept_and_logged_instead_of_guessed() {
        let mut preferred = Preferred::new();
        let change = preferred.set("UICTContentSizeCategoryEnormous");
        let line = change.notification.clone();
        // It changed, so observers are told the truth about what the host saw.
        assert_eq!(
            line,
            Some((
                NEW_VALUE_USER_INFO_KEY.to_string(),
                "UICTContentSizeCategoryEnormous".to_string()
            ))
        );
        assert_eq!(preferred.current(), "UICTContentSizeCategoryEnormous");
        assert!(!preferred.is_accessibility());
        let missing = change.missing.expect("unknown category logs a ranked line");
        assert!(missing.contains("rank=1/1"), "{missing}");
        // Recognised categories never produce a missing-API line.
        let normal = preferred.set(LARGE);
        assert_eq!(normal.missing, None);
        // Coming back to the unknown value is a real change, so it notifies, but
        // the ranked counter stays quiet until 64 hits.
        let again = preferred.set("UICTContentSizeCategoryEnormous");
        assert!(again.notification.is_some());
        assert_eq!(again.missing, None);
        // Setting it a third time changes nothing at all.
        let repeat = preferred.set("UICTContentSizeCategoryEnormous");
        assert_eq!(repeat.notification, None);
    }
}
