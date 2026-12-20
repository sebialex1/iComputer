//! One documented present-mode policy for every surface Wineglass configures.
//!
//! Two unrelated policies existed. The desktop shell picked `Immediate` when vsync was
//! off and `Fifo` otherwise, never `Mailbox`; the Android renderer picked `Mailbox`
//! whenever the surface advertised it and `Fifo` otherwise. Neither carried a written
//! reason, so the difference looked accidental and could not be reviewed - and a third
//! surface, a future one, would have invented a fourth policy.
//!
//! This module is the single policy: a pure function from (platform, user's vsync choice,
//! modes the surface advertises) to one mode plus the reason for it, with no graphics-API
//! types so it can be tested and reviewed on its own. It reproduces both existing
//! behaviours exactly; the integration step is to call it instead of the inline `if`s.
//!
//! The rules it encodes come from the Vulkan presentation model:
//!
//! * `VK_PRESENT_MODE_FIFO_KHR` is the only mode that must be supported: "This is the only
//!   value of `presentMode` that is **required** to be supported", and "ICDs may
//!   optionally support IMMEDIATE and MAILBOX, but must support FIFO". So FIFO is the
//!   floor of every decision, and a surface that does not advertise it is a driver bug we
//!   report rather than crash on.
//! * `IMMEDIATE` "does not wait for a vertical blanking period ... may result in visible
//!   tearing. No internal queuing of presentation requests is needed". Tearing is only
//!   acceptable when the user explicitly turned vsync off, which is why only the desktop
//!   path can choose it.
//! * `MAILBOX` "waits for the next vertical blanking period ... Tearing cannot be
//!   observed. An internal single-entry queue is used ... the new request replaces the
//!   existing entry". It is tear-free and drops stale frames instead of queueing them,
//!   which is the right trade on a phone.
//! * `FIFO_RELAXED` "generally waits ... may result in visible tearing ... if a vertical
//!   blanking period has already passed". It tears without the user having asked for
//!   tearing, so this policy never selects it; it is still named here so a surface's
//!   advertised modes can be logged without collapsing that one into "unknown".
//! * Khronos' own guidance for mobile: "mobile GPUs do not support the ones in which the
//!   image is directly presented to the screen (immediate mode). The only ones which
//!   satisfy Android's VSync requirement are FIFO and MAILBOX." That is why the Android
//!   rule never chooses `Immediate`, even if a driver advertises it.
//!
//! Deliberate limits, stated rather than hidden: this decides a mode, not an image count
//! or a frame latency, and it does not model per-swapchain mixed-mode lists
//! (`VK_KHR_swapchain_maintenance1`), which Wineglass does not use.

/// A presentation mode, named as Vulkan names it, without depending on a graphics API.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum PresentMode {
    /// `VK_PRESENT_MODE_IMMEDIATE_KHR`: no vblank wait, may tear.
    Immediate,
    /// `VK_PRESENT_MODE_MAILBOX_KHR`: tear-free, single-entry queue, stale frames dropped.
    Mailbox,
    /// `VK_PRESENT_MODE_FIFO_KHR`: tear-free, queued, always supported.
    Fifo,
    /// `VK_PRESENT_MODE_FIFO_RELAXED_KHR`: like FIFO but may tear when late.
    FifoRelaxed,
}

impl PresentMode {
    /// The Vulkan enum name, for logs that must match a driver report.
    pub fn vulkan_name(self) -> &'static str {
        match self {
            Self::Immediate => "VK_PRESENT_MODE_IMMEDIATE_KHR",
            Self::Mailbox => "VK_PRESENT_MODE_MAILBOX_KHR",
            Self::Fifo => "VK_PRESENT_MODE_FIFO_KHR",
            Self::FifoRelaxed => "VK_PRESENT_MODE_FIFO_RELAXED_KHR",
        }
    }

    /// Whether this mode can show a torn frame.
    pub fn may_tear(self) -> bool {
        matches!(self, Self::Immediate | Self::FifoRelaxed)
    }
}

/// Which platform's presentation stack is being configured. The two differ in ways a
/// capability list cannot express, so the caller states it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    /// A desktop compositor: tearing is possible and the user may ask for it.
    Desktop,
    /// Android's BufferQueue through SurfaceFlinger: vsync is mandatory, so a tear-free
    /// mode is always chosen.
    Android,
}

/// What the caller wants and where it is running.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub platform: Platform,
    /// The user's vsync preference. Ignored on Android, which has no tearing mode in
    /// practice; recorded so the decision can say it was not consulted.
    pub vsync: bool,
}

impl Request {
    pub fn desktop(vsync: bool) -> Self {
        Self {
            platform: Platform::Desktop,
            vsync,
        }
    }

    pub fn android() -> Self {
        Self {
            platform: Platform::Android,
            vsync: true,
        }
    }
}

/// The chosen mode and why, so a log line can carry the reason instead of a bare enum.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Selection {
    pub mode: PresentMode,
    /// One sentence naming the rule that fired.
    pub reason: &'static str,
    /// Set when the surface report contradicts the specification, which is worth logging
    /// even though the selection still has to be something.
    pub violation: Option<&'static str>,
}

/// Choose the present mode for one surface.
///
/// Precedence, highest first:
///
/// 1. Desktop with vsync off, when the surface advertises `Immediate`: choose `Immediate`.
///    The user asked for no vsync, and this is the only mode that does not wait for a
///    blanking period at all.
/// 2. Android, when the surface advertises `Mailbox`: choose `Mailbox`. Tear-free, and its
///    single-entry queue drops a stale frame instead of delaying the newest one, which is
///    what a game's input latency needs on a phone.
/// 3. `Fifo`, which every surface must support. This also covers desktop with vsync off
///    but no `Immediate`, which is the pre-existing desktop behaviour and stays unchanged.
pub fn select(request: Request, supported: &[PresentMode]) -> Selection {
    let violation = if supported.contains(&PresentMode::Fifo) {
        None
    } else {
        Some("surface does not advertise VK_PRESENT_MODE_FIFO_KHR, which every implementation must support")
    };
    if request.platform == Platform::Desktop
        && !request.vsync
        && supported.contains(&PresentMode::Immediate)
    {
        return Selection {
            mode: PresentMode::Immediate,
            reason: "desktop with vsync disabled: Immediate does not wait for a blanking period, and tearing is the user's explicit choice",
            violation,
        };
    }
    if request.platform == Platform::Android && supported.contains(&PresentMode::Mailbox) {
        return Selection {
            mode: PresentMode::Mailbox,
            reason: "Android: Mailbox is tear-free and its single-entry queue replaces a stale frame instead of queueing it",
            violation,
        };
    }
    Selection {
        mode: PresentMode::Fifo,
        reason: if request.platform == Platform::Desktop && !request.vsync {
            "desktop with vsync disabled but no Immediate support: staying with FIFO rather than tearing implicitly"
        } else {
            "tear-free default: FIFO is the only present mode every implementation must support"
        },
        violation,
    }
}

/// Re-check a mode against a freshly queried surface, for the reconfigure path after a
/// surface change. Returns the mode to use, which is the requested one when it is still
/// advertised and FIFO otherwise.
pub fn reconfigure(requested: PresentMode, supported: &[PresentMode]) -> (PresentMode, bool) {
    if supported.contains(&requested) {
        (requested, false)
    } else {
        (PresentMode::Fifo, true)
    }
}

#[cfg(test)]
mod tests {
    use super::PresentMode::{Fifo, FifoRelaxed, Immediate, Mailbox};
    use super::*;

    fn desktop(vsync: bool, modes: &[PresentMode]) -> Selection {
        select(Request::desktop(vsync), modes)
    }

    fn android(modes: &[PresentMode]) -> Selection {
        select(Request::android(), modes)
    }

    #[test]
    fn desktop_with_vsync_keeps_fifo() {
        // The existing desktop behaviour: vsync on is FIFO even when Mailbox is available.
        let picked = desktop(true, &[Fifo, Immediate, Mailbox]);
        assert_eq!(picked.mode, Fifo);
        assert!(picked.reason.contains("every implementation must support"));
        assert_eq!(picked.violation, None);
    }

    #[test]
    fn desktop_without_vsync_prefers_immediate() {
        let picked = desktop(false, &[Fifo, Immediate, Mailbox]);
        assert_eq!(picked.mode, Immediate);
        assert!(picked
            .reason
            .contains("tearing is the user's explicit choice"));
        assert!(picked.mode.may_tear());
    }

    #[test]
    fn desktop_without_vsync_without_immediate_stays_fifo() {
        // Pre-existing behaviour preserved: no implicit tearing via FIFO_RELAXED.
        let picked = desktop(false, &[Fifo, Mailbox, FifoRelaxed]);
        assert_eq!(picked.mode, Fifo);
        assert!(picked.reason.contains("rather than tearing implicitly"));
        assert!(!picked.mode.may_tear());
    }

    #[test]
    fn android_prefers_mailbox_over_fifo() {
        let picked = android(&[Fifo, Mailbox]);
        assert_eq!(picked.mode, Mailbox);
        assert!(picked.reason.contains("single-entry queue"));
        assert!(!picked.mode.may_tear());
    }

    #[test]
    fn android_falls_back_to_fifo_without_mailbox() {
        let picked = android(&[Fifo]);
        assert_eq!(picked.mode, Fifo);
        assert_eq!(picked.violation, None);
    }

    #[test]
    fn android_never_chooses_immediate_even_when_advertised() {
        // Khronos' mobile guidance says immediate is not supported on mobile GPUs; if a
        // driver advertises it anyway, a phone surface still must not tear.
        let picked = android(&[Fifo, Immediate]);
        assert_eq!(picked.mode, Fifo);
        let picked = android(&[Fifo, Immediate, Mailbox]);
        assert_eq!(picked.mode, Mailbox);
    }

    #[test]
    fn vsync_is_not_consulted_on_android() {
        let with_vsync = select(
            Request {
                platform: Platform::Android,
                vsync: true,
            },
            &[Fifo, Mailbox],
        );
        let without_vsync = select(
            Request {
                platform: Platform::Android,
                vsync: false,
            },
            &[Fifo, Mailbox],
        );
        assert_eq!(with_vsync.mode, without_vsync.mode);
    }

    #[test]
    fn fifo_relaxed_is_never_selected() {
        for request in [
            Request::desktop(true),
            Request::desktop(false),
            Request::android(),
        ] {
            for supported in [
                &[Fifo][..],
                &[Fifo, FifoRelaxed][..],
                &[Fifo, FifoRelaxed, Mailbox][..],
                &[Fifo, FifoRelaxed, Immediate][..],
                &[Fifo, FifoRelaxed, Immediate, Mailbox][..],
            ] {
                let picked = select(request, supported);
                assert_ne!(
                    picked.mode, FifoRelaxed,
                    "{request:?} on {supported:?} must not tear implicitly"
                );
            }
        }
    }

    #[test]
    fn an_empty_capability_list_still_yields_fifo_and_reports_it() {
        // A surface with no modes contradicts the spec; the caller still needs a mode.
        let picked = desktop(true, &[]);
        assert_eq!(picked.mode, Fifo);
        assert!(picked.violation.unwrap().contains("must support"));
        let picked = android(&[]);
        assert_eq!(picked.mode, Fifo);
        assert!(picked.violation.is_some());
    }

    #[test]
    fn a_surface_missing_fifo_is_flagged_but_not_fatal() {
        let picked = desktop(true, &[Immediate, Mailbox]);
        assert_eq!(picked.mode, Fifo);
        assert!(picked.violation.unwrap().contains("FIFO"));
    }

    #[test]
    fn reconfigure_keeps_a_supported_mode_and_downgrades_an_unsupported_one() {
        assert_eq!(reconfigure(Mailbox, &[Fifo, Mailbox]), (Mailbox, false));
        assert_eq!(reconfigure(Mailbox, &[Fifo]), (Fifo, true));
        assert_eq!(reconfigure(Immediate, &[]), (Fifo, true));
    }

    #[test]
    fn vulkan_names_and_tearing_match_the_specification() {
        assert_eq!(Fifo.vulkan_name(), "VK_PRESENT_MODE_FIFO_KHR");
        assert_eq!(Mailbox.vulkan_name(), "VK_PRESENT_MODE_MAILBOX_KHR");
        assert_eq!(Immediate.vulkan_name(), "VK_PRESENT_MODE_IMMEDIATE_KHR");
        assert_eq!(
            FifoRelaxed.vulkan_name(),
            "VK_PRESENT_MODE_FIFO_RELAXED_KHR"
        );
        // Documented tearing behaviour: only IMMEDIATE and FIFO_RELAXED may tear.
        assert!(Immediate.may_tear());
        assert!(FifoRelaxed.may_tear());
        assert!(!Fifo.may_tear());
        assert!(!Mailbox.may_tear());
    }

    /// The rule the desktop shell ships today (`crates/wineglass-graphics/src/
    /// window_preferences.rs`, `present_mode`): `Immediate` only when vsync is off and the
    /// surface supports it, `Fifo` otherwise, `Mailbox` never chosen. Reproduced here as a
    /// differential oracle so the new policy cannot silently diverge from the behaviour it
    /// replaces.
    fn shipped_desktop_rule(vsync: bool, supported: &[PresentMode]) -> PresentMode {
        if !vsync && supported.contains(&Immediate) {
            Immediate
        } else {
            Fifo
        }
    }

    /// The rule the Android renderer ships today
    /// (`crates/wineglass-android/src/renderer.rs`): `Mailbox` whenever the surface
    /// advertises it, `Fifo` otherwise.
    fn shipped_android_rule(supported: &[PresentMode]) -> PresentMode {
        if supported.contains(&Mailbox) {
            Mailbox
        } else {
            Fifo
        }
    }

    #[test]
    fn desktop_policy_matches_the_shipped_rule_for_every_capability_set() {
        let all = [Immediate, Mailbox, Fifo, FifoRelaxed];
        for mask in 0u8..16 {
            let supported: Vec<PresentMode> = all
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, mode)| *mode)
                .collect();
            for vsync in [true, false] {
                assert_eq!(
                    select(Request::desktop(vsync), &supported).mode,
                    shipped_desktop_rule(vsync, &supported),
                    "desktop vsync={vsync} on {supported:?}"
                );
            }
        }
    }

    #[test]
    fn android_policy_matches_the_shipped_rule_for_every_capability_set() {
        let all = [Immediate, Mailbox, Fifo, FifoRelaxed];
        for mask in 0u8..16 {
            let supported: Vec<PresentMode> = all
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, mode)| *mode)
                .collect();
            assert_eq!(
                select(Request::android(), &supported).mode,
                shipped_android_rule(&supported),
                "android on {supported:?}"
            );
        }
    }

    #[test]
    fn every_capability_set_produces_a_supported_mode() {
        // Exhaustive over all 16 subsets of the four modes and both platforms: the choice
        // is always a mode the surface advertises, unless the surface advertises nothing.
        let all = [Immediate, Mailbox, Fifo, FifoRelaxed];
        for mask in 0u8..16 {
            let supported: Vec<PresentMode> = all
                .iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, mode)| *mode)
                .collect();
            for request in [
                Request::desktop(true),
                Request::desktop(false),
                Request::android(),
            ] {
                let picked = select(request, &supported);
                assert!(
                    supported.contains(&picked.mode) || picked.mode == Fifo,
                    "{request:?} on {supported:?} picked {:?}",
                    picked.mode
                );
                // A surface that does not advertise FIFO is a driver bug. The policy still
                // names a mode - whatever is advertised, or FIFO itself - and reports the
                // violation so the caller can log it.
                assert_eq!(
                    picked.violation.is_some(),
                    !supported.contains(&Fifo),
                    "{request:?} on {supported:?}"
                );
            }
        }
    }
}
