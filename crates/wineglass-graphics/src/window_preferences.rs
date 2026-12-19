//! Presentation-only preferences read by a native Wineglass worker.
use std::ffi::OsString;
use wineglass_host::LocalTimeInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowPreferences {
    pub scale_percent: u16,
    pub vsync: bool,
    pub status_bar: bool,
    pub clock_24h: Option<bool>,
}

impl Default for WindowPreferences {
    fn default() -> Self {
        Self {
            scale_percent: 100,
            vsync: true,
            status_bar: true,
            clock_24h: None,
        }
    }
}

impl WindowPreferences {
    pub(crate) fn from_env() -> Self {
        Self::read(|key| std::env::var_os(key))
    }

    fn read(mut lookup: impl FnMut(&str) -> Option<OsString>) -> Self {
        fn option<T>(
            lookup: &mut impl FnMut(&str) -> Option<OsString>,
            key: &str,
            parse: impl FnOnce(&str) -> Option<T>,
            expected: &str,
        ) -> Option<T> {
            let raw = lookup(key)?;
            let result = raw.to_str().and_then(parse);
            if result.is_none() {
                eprintln!("[wineglass:settings] ignoring invalid {key}; expected {expected}");
            }
            result
        }
        let percentage = |s: &str| {
            if !(2..=3).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<u16>().ok().filter(|n| (50..=200).contains(n))
        };
        let boolean = |s: &str| match s {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        };
        let defaults = Self::default();
        Self {
            scale_percent: option(
                &mut lookup,
                "WINEGLASS_WINDOW_SCALE",
                percentage,
                "50..=200",
            )
            .unwrap_or(defaults.scale_percent),
            vsync: option(&mut lookup, "WINEGLASS_VSYNC", boolean, "0 or 1")
                .unwrap_or(defaults.vsync),
            status_bar: option(&mut lookup, "WINEGLASS_STATUS_BAR", boolean, "0 or 1")
                .unwrap_or(defaults.status_bar),
            clock_24h: option(&mut lookup, "WINEGLASS_CLOCK_24H", boolean, "0 or 1"),
        }
    }

    pub(crate) fn scaled_size(self, source: (f32, f32)) -> (f64, f64) {
        let scale = f64::from(self.scale_percent) / 100.0;
        (f64::from(source.0) * scale, f64::from(source.1) * scale)
    }

    pub(crate) fn minimum_size(self, source: (f32, f32)) -> (f64, f64) {
        let (w, h) = self.scaled_size(source);
        // Keep the old 260-point target wherever it doesn't prevent an
        // explicitly smaller initial window from honoring its scale.
        (w.min(260.0), h.min(260.0))
    }

    pub(crate) fn size_after_guest_resize(
        self,
        source: (f32, f32),
        maximized: bool,
        fullscreen: bool,
    ) -> Option<(f64, f64)> {
        (!maximized && !fullscreen).then(|| self.scaled_size(source))
    }

    pub(crate) fn present_mode(self, modes: &[wgpu::PresentMode]) -> wgpu::PresentMode {
        if !self.vsync && modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else {
            // FIFO is wgpu's guaranteed supported VSync mode. Mailbox is
            // still sync'd; don't pass it off as VSync disabled.
            wgpu::PresentMode::Fifo
        }
    }

    pub(crate) fn shows_status(self, app_shows: bool) -> bool {
        self.status_bar && app_shows
    }

    pub(crate) fn format_clock(self, mut time: LocalTimeInfo) -> String {
        if let Some(prefer_24h) = self.clock_24h {
            time.prefer_24h = prefer_24h;
        }
        time.format_status_bar()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::PresentMode::{Fifo, Immediate, Mailbox};

    fn settings(values: &[(&str, &str)]) -> WindowPreferences {
        WindowPreferences::read(|key| {
            values
                .iter()
                .find_map(|&(name, value)| (key == name).then(|| OsString::from(value)))
        })
    }

    #[test]
    fn native_window_setting_defaults_and_invalid_options_keep_safe_behavior() {
        let expected = WindowPreferences::default();
        assert_eq!(settings(&[]), expected);
        for invalid in ["NaN", "1.5", "+100", " 150", "201", "49", "", "1000"] {
            assert_eq!(
                settings(&[
                    ("WINEGLASS_WINDOW_SCALE", invalid),
                    ("WINEGLASS_VSYNC", "false"),
                    ("WINEGLASS_STATUS_BAR", "yes"),
                    ("WINEGLASS_CLOCK_24H", "2"),
                ]),
                expected
            );
        }
        let one_invalid = settings(&[("WINEGLASS_WINDOW_SCALE", "bad"), ("WINEGLASS_VSYNC", "0")]);
        assert_eq!(one_invalid.scale_percent, 100);
        assert!(!one_invalid.vsync);
    }

    #[test]
    fn native_window_scale_preserves_aspect_and_user_maximize_or_fullscreen() {
        let scale = settings(&[("WINEGLASS_WINDOW_SCALE", "150")]);
        let landscape_guest = (844., 390.);
        let portrait_guest = (390., 844.);
        assert_eq!(scale.scaled_size(landscape_guest), (1266., 585.));
        assert_eq!(
            scale.size_after_guest_resize(portrait_guest, false, false),
            Some((585., 1266.))
        );
        assert_eq!(
            scale.size_after_guest_resize(portrait_guest, true, false),
            None
        );
        assert_eq!(
            scale.size_after_guest_resize(portrait_guest, false, true),
            None
        );
        let half = settings(&[("WINEGLASS_WINDOW_SCALE", "50")]);
        assert_eq!(half.scaled_size(portrait_guest), (195., 422.));
        assert_eq!(half.minimum_size(portrait_guest), (195., 260.));
    }

    #[test]
    fn native_window_vsync_requires_an_advertised_no_vsync_mode() {
        assert_eq!(settings(&[]).present_mode(&[Fifo, Immediate]), Fifo);
        let no_sync = settings(&[("WINEGLASS_VSYNC", "0")]);
        assert_eq!(no_sync.present_mode(&[Fifo, Immediate]), Immediate);
        assert_eq!(no_sync.present_mode(&[Mailbox, Fifo]), Fifo);
    }

    #[test]
    fn native_window_status_never_overrides_an_apps_hidden_preference() {
        assert!(settings(&[("WINEGLASS_STATUS_BAR", "1")]).shows_status(true));
        assert!(!settings(&[("WINEGLASS_STATUS_BAR", "1")]).shows_status(false));
        assert!(!settings(&[("WINEGLASS_STATUS_BAR", "0")]).shows_status(true));
    }

    #[test]
    fn native_window_clock_uses_local_hour_with_explicit_or_locale_format() {
        let time = LocalTimeInfo {
            year: 2026,
            month: 12,
            day: 19,
            hour: 21,
            minute: 5,
            second: 0,
            utc_offset_secs: 7200,
            tz_name: "LOCAL".into(),
            prefer_24h: false,
        };
        assert_eq!(settings(&[]).format_clock(time.clone()), "9:05");
        assert_eq!(
            settings(&[("WINEGLASS_CLOCK_24H", "1")]).format_clock(time.clone()),
            "21:05"
        );
        assert_eq!(
            settings(&[("WINEGLASS_CLOCK_24H", "0")]).format_clock(LocalTimeInfo {
                prefer_24h: true,
                ..time
            }),
            "9:05"
        );
    }
}
