//! Host-side gesture concerns only.
//!
//! Pinch, swipe and long press are recognised by UIKit gesture recognizers
//! running inside the guest. The host's job is to deliver faithful per-finger
//! touches (id, phase, position, event time) and to keep the Android system
//! back-gesture from stealing edge touches. No recognizer is synthesised here.
//! Pure logic (no Android types) so it is unit-testable on the desktop.

/// The persisted, user-visible form of the exclusions below: which edges, and
/// the dp geometry of the band. Declared here because the geometry it feeds is
/// [`edge_exclusions`], and because the settings are only meaningful through it.
#[path = "launcher/gesture_exclusion_settings.rs"]
pub mod exclusion_settings;

/// Android caps system-gesture exclusion at 200dp of height per edge.
pub const MAX_EXCLUSION_DP: f32 = 200.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Began,
    Moved,
    Ended,
    Cancelled,
}

/// Raw action as reported by the platform for one motion event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Down,
    PointerDown,
    Move,
    PointerUp,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Finger {
    pub id: i32,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Touch {
    pub id: i32,
    pub phase: Phase,
    pub x: f32,
    pub y: f32,
    /// Platform event time (monotonic, nanoseconds), not host receive time.
    pub time_ns: i64,
}

/// Turns whole motion events into one `Touch` per affected finger.
#[derive(Default, Debug)]
pub struct Tracker {
    last: Vec<Finger>,
}

impl Tracker {
    pub fn active(&self) -> usize {
        self.last.len()
    }

    /// `action_index` is the index into `fingers` for PointerDown/PointerUp.
    pub fn feed(
        &mut self,
        action: Action,
        action_index: usize,
        fingers: &[Finger],
        time_ns: i64,
    ) -> Vec<Touch> {
        let mk = |f: &Finger, phase| Touch { id: f.id, phase, x: f.x, y: f.y, time_ns };
        let mut out = Vec::new();
        match action {
            Action::Down | Action::PointerDown => {
                if let Some(f) = fingers.get(action_index) {
                    out.push(mk(f, Phase::Began));
                    self.last.retain(|l| l.id != f.id);
                    self.last.push(*f);
                }
            }
            Action::Move => {
                // Every finger that moved, not just the first.
                for f in fingers {
                    if self.last.iter().find(|l| l.id == f.id).map_or(false, |l| l.x != f.x || l.y != f.y) {
                        out.push(mk(f, Phase::Moved));
                    }
                }
                self.last = fingers.to_vec();
            }
            Action::PointerUp | Action::Up => {
                if let Some(f) = fingers.get(action_index) {
                    out.push(mk(f, Phase::Ended));
                    self.last.retain(|l| l.id != f.id);
                }
            }
            Action::Cancel => {
                // Cancel applies to all fingers in the gesture.
                for f in self.last.drain(..) {
                    out.push(mk(&f, Phase::Cancelled));
                }
            }
        }
        out
    }
}

/// Edge exclusion rects `(left, top, right, bottom)` in pixels so the system
/// back gesture does not consume guest swipes starting at a screen edge.
/// A band of `band_dp` height is centred vertically on each side, clamped to
/// the platform limit. Returns empty for degenerate sizes.
pub fn edge_exclusions(width: i32, height: i32, density: f32, edge_dp: f32, band_dp: f32) -> Vec<(i32, i32, i32, i32)> {
    if width <= 0 || height <= 0 || density <= 0.0 || edge_dp <= 0.0 || band_dp <= 0.0 {
        return Vec::new();
    }
    let band = (band_dp.min(MAX_EXCLUSION_DP) * density).round() as i32;
    let band = band.min(height);
    let edge = ((edge_dp * density).round() as i32).clamp(1, width / 2);
    let top = (height - band) / 2;
    vec![(0, top, edge, top + band), (width - edge, top, width, top + band)]
}

/// Long-press fidelity: duration between two platform event times, in seconds.
pub fn held_seconds(down_ns: i64, now_ns: i64) -> f64 {
    (now_ns - down_ns).max(0) as f64 / 1e9
}

/// The launcher's settings file, which is where the gesture choice lives: the
/// same `launcher.json` the launcher writes, so there is one settings file and
/// not a second place to look.
pub const SETTINGS_FILE: &str = "launcher.json";

/// The three fields of `launcher.json` this module reads. Unknown fields are
/// ignored, so the rest of the launcher's preferences parse as usual.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct PersistedChoice {
    /// `0` for no exclusion, `1` for both side edges.
    gesture_edges: u8,
    /// Width of the excluded strip along each chosen edge, in whole dp.
    gesture_edge_dp: u16,
    /// Height of the excluded band, in whole dp.
    gesture_band_dp: u16,
}

/// The settings a persisted choice stands for. Whole dp on disk, because a
/// slider does not need fractional dp and integral fields keep the settings
/// comparable without an epsilon.
pub fn settings_from_persisted(
    edges: u8,
    edge_dp: u16,
    band_dp: u16,
) -> exclusion_settings::GestureExclusionSettings {
    exclusion_settings::GestureExclusionSettings {
        edges: if edges == 1 {
            exclusion_settings::Edges::Both
        } else {
            exclusion_settings::Edges::None
        },
        edge_dp: f32::from(edge_dp),
        band_dp: f32::from(band_dp),
    }
}

/// The gesture exclusion the user last saved, read from `launcher.json` in the
/// app's files directory. No file, an unreadable file, a malformed file or a
/// missing field all mean the default: exclusion off, which is what the build
/// did before the setting existed.
pub fn load_settings(files: &std::path::Path) -> exclusion_settings::GestureExclusionSettings {
    let text = match std::fs::read_to_string(files.join(SETTINGS_FILE)) {
        Ok(text) => text,
        Err(_) => return exclusion_settings::GestureExclusionSettings::default(),
    };
    match serde_json::from_str::<PersistedChoice>(&text) {
        Ok(choice) => settings_from_persisted(
            choice.gesture_edges,
            choice.gesture_edge_dp,
            choice.gesture_band_dp,
        ),
        Err(_) => exclusion_settings::GestureExclusionSettings::default(),
    }
}

/// The exclusion rects in pixels for a persisted settings value, which is the
/// whole path from the user's choice to the numbers the platform takes: the
/// settings decide whether there is anything to exclude and how much dp; this
/// converts to pixels at the window's density and clamps to the platform limit.
/// Empty when the user turned exclusion off, which is `setSystemGestureExclusionRects`
/// being handed nothing rather than a band nobody asked for.
pub fn exclusion_rects(
    settings: &exclusion_settings::GestureExclusionSettings,
    width: i32,
    height: i32,
    density: f32,
) -> Vec<(i32, i32, i32, i32)> {
    match settings.plan() {
        Some(plan) => edge_exclusions(width, height, density, plan.edge_dp, plan.band_dp),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn f(id: i32, x: f32, y: f32) -> Finger { Finger { id, x, y } }

    #[test]
    fn two_finger_pinch_delivers_both_fingers() {
        let mut t = Tracker::default();
        let a = t.feed(Action::Down, 0, &[f(0, 100.0, 100.0)], 1);
        let b = t.feed(Action::PointerDown, 1, &[f(0, 100.0, 100.0), f(1, 200.0, 100.0)], 2);
        assert_eq!((a[0].phase, b[0].id, b[0].phase), (Phase::Began, 1, Phase::Began));
        let m = t.feed(Action::Move, 0, &[f(0, 90.0, 100.0), f(1, 210.0, 100.0)], 3);
        assert_eq!(m.len(), 2);
        assert!(m.iter().all(|x| x.phase == Phase::Moved && x.time_ns == 3));
        let u = t.feed(Action::PointerUp, 0, &[f(0, 90.0, 100.0), f(1, 210.0, 100.0)], 4);
        assert_eq!((u[0].id, u[0].phase), (0, Phase::Ended));
        assert_eq!(t.active(), 1);
    }

    #[test]
    fn only_moved_fingers_reported() {
        let mut t = Tracker::default();
        t.feed(Action::Down, 0, &[f(0, 1.0, 1.0)], 1);
        t.feed(Action::PointerDown, 1, &[f(0, 1.0, 1.0), f(1, 5.0, 5.0)], 2);
        let m = t.feed(Action::Move, 0, &[f(0, 1.0, 1.0), f(1, 6.0, 5.0)], 3);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].id, 1);
    }

    #[test]
    fn cancel_ends_every_finger() {
        let mut t = Tracker::default();
        t.feed(Action::Down, 0, &[f(0, 1.0, 1.0)], 1);
        t.feed(Action::PointerDown, 1, &[f(0, 1.0, 1.0), f(1, 5.0, 5.0)], 2);
        let c = t.feed(Action::Cancel, 0, &[], 3);
        assert_eq!(c.len(), 2);
        assert!(c.iter().all(|x| x.phase == Phase::Cancelled));
        assert_eq!(t.active(), 0);
    }

    #[test]
    fn exclusions_clamped_and_symmetric() {
        let r = edge_exclusions(1080, 2340, 3.0, 24.0, 500.0);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].3 - r[0].1, 600); // 200dp * 3
        assert_eq!(r[0].2, 72);
        assert_eq!(r[1].0, 1080 - 72);
        assert!(edge_exclusions(0, 100, 1.0, 10.0, 10.0).is_empty());
    }

    #[test]
    fn long_press_uses_event_times() {
        assert!((held_seconds(1_000_000_000, 1_500_000_000) - 0.5).abs() < 1e-9);
        assert_eq!(held_seconds(5, 1), 0.0);
    }

    #[test]
    fn persisted_edges_select_the_side_bands() {
        // 0 is "off", which is the default the build had before the setting.
        assert!(!settings_from_persisted(0, 24, 200).is_active());
        let both = settings_from_persisted(1, 24, 200);
        assert!(both.is_active());
        assert!(both.edges.left() && both.edges.right());
        assert_eq!(both.edge_dp, 24.0);
        assert_eq!(both.band_dp, 200.0);
        // An unknown value is off, not a guess at a third mode.
        assert!(!settings_from_persisted(7, 24, 200).is_active());
    }

    #[test]
    fn exclusion_rects_follow_the_settings_and_the_density() {
        let off = settings_from_persisted(0, 24, 200);
        assert!(exclusion_rects(&off, 1080, 2340, 3.0).is_empty());
        let on = settings_from_persisted(1, 24, 200);
        let rects = exclusion_rects(&on, 1080, 2340, 3.0);
        assert_eq!(rects.len(), 2);
        // 24dp at density 3 is 72 px, 200dp is 600 px, centred vertically.
        assert_eq!(rects[0], (0, 870, 72, 1470));
        assert_eq!(rects[1], (1008, 870, 1080, 1470));
        // A window that has not been laid out yet has no rects to give.
        assert!(exclusion_rects(&on, 0, 0, 3.0).is_empty());
    }

    #[test]
    fn settings_are_read_back_from_the_launcher_file() {
        let dir = std::env::temp_dir().join(format!("wg-gestures-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        // No file at all is the default: off.
        assert!(!load_settings(&dir).is_active());
        // The launcher's own file, with the other preferences alongside.
        std::fs::write(
            dir.join(SETTINGS_FILE),
            r#"{"hidden":[],"accent":1,"gesture_edges":1,"gesture_edge_dp":18,"gesture_band_dp":120}"#,
        )
        .expect("write settings");
        let loaded = load_settings(&dir);
        assert!(loaded.is_active());
        assert_eq!((loaded.edge_dp, loaded.band_dp), (18.0, 120.0));
        // A corrupt file falls back to off rather than failing the host.
        std::fs::write(dir.join(SETTINGS_FILE), "{not json").expect("write broken");
        assert!(!load_settings(&dir).is_active());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
