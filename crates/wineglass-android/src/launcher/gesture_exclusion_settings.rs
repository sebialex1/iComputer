//! User-visible gesture exclusion settings.
//!
//! The guest's own edge gestures (a `UIScreenEdgePanGestureRecognizer`, a
//! `UIScrollView` bounce) arrive as touches that start at the screen edge, and
//! Android's system back gesture competes for exactly those touches. The host
//! tells the system which edge bands belong to the guest with
//! `View.setSystemGestureExclusionRects`, and the band geometry that feeds it is
//! computed by `crate::gestures::edge_exclusions`. Until now that geometry was
//! fixed in code and nothing consumed it, so the user had no way to widen or
//! turn off the exclusion when it swallowed a system gesture they wanted.
//!
//! This type is the persisted, validated form of those two numbers. It is kept
//! free of crate dependencies on purpose: it is pure policy, it is unit-tested
//! standalone, and the pixel conversion stays in `gestures` where the density
//! and platform clamp already live.
//!
//! Android's rule that shapes the defaults: the system "will put a limit of
//! 200dp on the vertical extent of the exclusions it takes into account", and
//! that limit does not apply while the navigation bar is stickily hidden or for
//! the input method and home activity. So a band wider than 200dp is not an
//! error, it is simply not counted; the settings clamp to the accounted range
//! instead of silently presenting a slider that does nothing past the end.

/// The largest vertical extent, in dp, that the platform counts per edge.
pub const MAX_BAND_DP: f32 = 200.0;

/// Default edge width: 24dp is the width Android itself uses for the system
/// gesture inset on the sides of the screen.
pub const DEFAULT_EDGE_DP: f32 = 24.0;

/// Default band height: the full platform-accounted extent, so the guest keeps
/// every edge touch the system will give it.
pub const DEFAULT_BAND_DP: f32 = MAX_BAND_DP;

/// Which screen edges the exclusion applies to.
///
/// A guest that only uses the leading edge (a back-swipe navigation stack) needs
/// no exclusion on the trailing edge, and leaving it free keeps Android's own
/// gestures working on that side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Edges {
    /// No exclusion at all; the system keeps every edge gesture.
    #[default]
    None,
    /// Both side edges, the pre-existing behaviour of the geometry helper.
    Both,
}

impl Edges {
    /// Whether the left (screen origin side) edge is excluded.
    pub fn left(self) -> bool {
        matches!(self, Edges::Both)
    }

    /// Whether the right edge is excluded.
    pub fn right(self) -> bool {
        matches!(self, Edges::Both)
    }
}

/// The persisted gesture exclusion choice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GestureExclusionSettings {
    pub edges: Edges,
    /// Width of the excluded strip along each chosen edge, in dp.
    pub edge_dp: f32,
    /// Height of the excluded band, in dp, centred vertically.
    pub band_dp: f32,
}

impl Default for GestureExclusionSettings {
    /// Off by default: exclusion changes how the system's own back gesture
    /// behaves, so it stays exactly as the build behaved before this setting
    /// existed until the user turns it on.
    fn default() -> Self {
        GestureExclusionSettings {
            edges: Edges::None,
            edge_dp: DEFAULT_EDGE_DP,
            band_dp: DEFAULT_BAND_DP,
        }
    }
}

/// What the settings layer hands to the geometry helper.
///
/// Both fields are in dp; `crate::gestures::edge_exclusions` multiplies by the
/// display density and applies its own pixel clamp.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExclusionPlan {
    pub edge_dp: f32,
    pub band_dp: f32,
}

impl GestureExclusionSettings {
    /// Clamp every field into the range the platform actually accounts for.
    ///
    /// Out-of-range values are clamped rather than rejected: a persisted file
    /// written by a newer build, or a hand-edited one, must not make the
    /// launcher refuse to start. NaN and infinity cannot come from the UI but
    /// can come from a corrupted file, and they fall back to the defaults.
    pub fn normalized(mut self) -> Self {
        if !self.edge_dp.is_finite() || self.edge_dp <= 0.0 {
            self.edge_dp = DEFAULT_EDGE_DP;
        }
        if !self.band_dp.is_finite() || self.band_dp <= 0.0 {
            self.band_dp = DEFAULT_BAND_DP;
        }
        self.edge_dp = self.edge_dp.min(MAX_BAND_DP);
        self.band_dp = self.band_dp.min(MAX_BAND_DP);
        self
    }

    /// The dp geometry to exclude, or `None` when the user turned exclusion off.
    pub fn plan(&self) -> Option<ExclusionPlan> {
        let normalized = self.normalized();
        if normalized.edges == Edges::None {
            return None;
        }
        Some(ExclusionPlan {
            edge_dp: normalized.edge_dp,
            band_dp: normalized.band_dp,
        })
    }

    /// Whether the exclusion would currently ask for anything at all.
    pub fn is_active(&self) -> bool {
        self.plan().is_some()
    }

    /// A one-line summary for the log, so a bug report shows the actual choice.
    pub fn describe(&self) -> String {
        match self.plan() {
            None => "gesture exclusion off".to_string(),
            Some(plan) => format!(
                "gesture exclusion left={} right={} edge={:.1}dp band={:.1}dp",
                self.edges.left(),
                self.edges.right(),
                plan.edge_dp,
                plan.band_dp
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preserves_the_behaviour_before_the_setting_existed() {
        // Nothing consumed the geometry before, so the default must ask for no
        // exclusion rather than quietly starting to fight the system gesture.
        let settings = GestureExclusionSettings::default();
        assert_eq!(settings.edges, Edges::None);
        assert_eq!(settings.plan(), None);
        assert!(!settings.is_active());
        assert_eq!(settings.describe(), "gesture exclusion off");
    }

    #[test]
    fn enabling_the_left_edge_produces_the_expected_plan() {
        let settings = GestureExclusionSettings {
            edges: Edges::Both,
            edge_dp: 30.0,
            band_dp: 120.0,
        };
        assert_eq!(
            settings.plan(),
            Some(ExclusionPlan {
                edge_dp: 30.0,
                band_dp: 120.0
            })
        );
        assert!(settings.is_active());
        assert!(settings.edges.left() && settings.edges.right());
        assert_eq!(
            settings.describe(),
            "gesture exclusion left=true right=true edge=30.0dp band=120.0dp"
        );
    }

    #[test]
    fn band_is_clamped_to_the_extent_the_platform_accounts_for() {
        // 500dp would be silently ignored past 200dp by the system, so the
        // slider range and the stored value both stop at the accounted limit.
        let settings = GestureExclusionSettings {
            edges: Edges::Both,
            edge_dp: 24.0,
            band_dp: 500.0,
        }
        .normalized();
        assert_eq!(settings.band_dp, MAX_BAND_DP);
        assert_eq!(settings.plan().unwrap().band_dp, 200.0);

        // Exactly at the limit is kept, not clamped away.
        let at_limit = GestureExclusionSettings {
            edges: Edges::Both,
            edge_dp: 24.0,
            band_dp: 200.0,
        }
        .normalized();
        assert_eq!(at_limit.band_dp, 200.0);
    }

    #[test]
    fn degenerate_values_fall_back_instead_of_reaching_the_platform() {
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let settings = GestureExclusionSettings {
                edges: Edges::Both,
                edge_dp: bad,
                band_dp: bad,
            }
            .normalized();
            assert!(
                settings.edge_dp.is_finite() && settings.edge_dp > 0.0,
                "edge_dp {bad} must not survive"
            );
            assert!(
                settings.band_dp.is_finite() && settings.band_dp > 0.0,
                "band_dp {bad} must not survive"
            );
            assert_eq!(settings.edge_dp, DEFAULT_EDGE_DP);
            assert_eq!(settings.band_dp, DEFAULT_BAND_DP);
        }
    }

    #[test]
    fn edge_width_is_clamped_to_the_same_bound() {
        let settings = GestureExclusionSettings {
            edges: Edges::Both,
            edge_dp: 900.0,
            band_dp: 40.0,
        }
        .normalized();
        assert_eq!(settings.edge_dp, MAX_BAND_DP);
    }

    #[test]
    fn plan_normalizes_on_the_way_out() {
        // A caller that never called `normalized` still cannot send a bad value
        // to the platform: `plan` normalizes.
        let settings = GestureExclusionSettings {
            edges: Edges::Both,
            edge_dp: f32::NAN,
            band_dp: 1.0e9,
        };
        let plan = settings.plan().expect("enabled");
        assert_eq!(plan.edge_dp, DEFAULT_EDGE_DP);
        assert_eq!(plan.band_dp, MAX_BAND_DP);
    }

    #[test]
    fn edges_control_which_sides_are_reported() {
        assert!(!Edges::None.left() && !Edges::None.right());
        assert!(Edges::Both.left() && Edges::Both.right());
    }

    #[test]
    fn a_settings_round_trip_through_normalize_is_stable() {
        // Persisting, reloading and normalizing again must not drift, otherwise
        // a saved value would creep toward a clamp on every launch.
        let settings = GestureExclusionSettings {
            edges: Edges::Both,
            edge_dp: 33.0,
            band_dp: 175.0,
        };
        let once = settings.normalized();
        let twice = once.normalized();
        assert_eq!(once, twice);
        assert_eq!(once, settings);
    }
}
