//! Opt-in resource-phase timings. Report only fixed categories/counts, never
//! source names, contents, pointers, or per-operation trace lines.
use std::{
    fmt,
    time::{Duration, Instant},
};

const SLOW: Duration = Duration::from_millis(40);
const MAX_EARLY_REPORTS: u8 = 16;
const MAX_LIVE_REPORTS: u8 = 32;
const MAX_TIMED_PER_CLASS: u32 = 128;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    ImageDecode,
    Plist,
    TextureNull,
    TextureData,
    BundleFopen,
    HostFopen,
}

const LABELS: [&str; 6] = [
    "image_decode",
    "plist",
    "texture_null",
    "texture_data",
    "bundle_fopen",
    "host_fopen",
];

#[derive(Debug, Clone, Copy, Default)]
struct Row {
    calls: u32,
    succeeded: u32,
    timed: u32,
    input_bytes: u64,
    rgba_bytes: u64,
    elapsed: Duration,
    maximum: Duration,
}

#[derive(Debug, Clone)]
pub(crate) struct Report {
    rows: [Row; LABELS.len()],
    early: bool,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        write!(f, "calls/succeeded/timed")?;
        for (label, row) in LABELS.into_iter().zip(&self.rows) {
            if row.calls != 0 {
                write!(
                    f,
                    " {label}={}/{}/{},in_bytes={},rgba_bytes={},total_ms={:.2},max_ms={:.2}",
                    row.calls,
                    row.succeeded,
                    row.timed,
                    row.input_bytes,
                    row.rgba_bytes,
                    ms(row.elapsed),
                    ms(row.maximum),
                )?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Profiler {
    current: Option<Report>,
    early_reports: u8,
    live_reports: u8,
}

impl Profiler {
    pub(crate) fn begin(&mut self, early: bool) {
        let budget = if early {
            self.early_reports < MAX_EARLY_REPORTS
        } else {
            self.live_reports < MAX_LIVE_REPORTS
        };
        self.current = budget.then_some(Report {
            rows: [Row::default(); LABELS.len()],
            early,
        });
    }

    pub(crate) fn start(&self, kind: Kind) -> Option<Instant> {
        (self.current.as_ref()?.rows[kind as usize].timed < MAX_TIMED_PER_CLASS).then(Instant::now)
    }

    pub(crate) fn record(
        &mut self,
        kind: Kind,
        started: Option<Instant>,
        input_bytes: u64,
        rgba_bytes: u64,
        succeeded: bool,
    ) {
        let Some(report) = &mut self.current else {
            return;
        };
        let row = &mut report.rows[kind as usize];
        row.calls = row.calls.saturating_add(1);
        row.succeeded = row.succeeded.saturating_add(u32::from(succeeded));
        row.input_bytes = row.input_bytes.saturating_add(input_bytes);
        row.rgba_bytes = row.rgba_bytes.saturating_add(rgba_bytes);
        if let Some(started) = started {
            let time = started.elapsed();
            row.timed += 1;
            row.elapsed = row.elapsed.saturating_add(time);
            row.maximum = row.maximum.max(time);
        }
    }

    pub(crate) fn finish(&mut self, elapsed: Duration) -> Option<Report> {
        let report = self.current.take()?;
        if (!report.early && elapsed < SLOW) || report.rows.iter().all(|row| row.calls == 0) {
            return None;
        }
        if report.early {
            self.early_reports += 1;
        } else {
            self.live_reports += 1;
        }
        Some(report)
    }
}

/// Keep instrumentation scoped to work already entered by the launcher.
impl crate::FrameworkState {
    pub fn begin_resource_phase_profile(&mut self, early: bool) {
        self.resource_phase_profile.begin(early);
    }

    pub fn finish_resource_phase_profile(
        &mut self,
        elapsed: Duration,
    ) -> Option<impl fmt::Display> {
        self.resource_phase_profile.finish(elapsed)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        install_framework_stubs, AppContainer, FrameworkState, GuestMemory, StubOutcome,
        StubRegistry,
    };
    use image::ImageEncoder;
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[test]
    fn actual_guest_stubs_report_only_scoped_resource_counts_and_bytes() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1100, &[10, 20, 30, 40]).unwrap();
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[3, 5, 7, 9], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        let mut xml = Vec::new();
        plist::Value::String("not-logged-contents".into())
            .to_writer_xml(&mut xml)
            .unwrap();
        let (png_len, xml_len) = (png.len(), xml.len());
        let (image_class, dict_class, decode, parse, path) = {
            let mut s = state.lock().unwrap();
            s.current_context = 1;
            s.objc
                .register_class("NSDictionary", Some("NSObject"), vec![]);
            s.data_blobs.insert(0x701, png);
            s.container = Some(AppContainer {
                id: "org.example.profiling".into(),
                root: "dummy".into(),
                files: [("not-logged-fixture.plist".into(), std::sync::Arc::new(xml))]
                    .into_iter()
                    .collect(),
                landscape: false,
                hidden: false,
            });
            (
                s.objc.class_handle("UIImage").unwrap(),
                s.objc.class_handle("NSDictionary").unwrap(),
                s.objc.intern_selector("imageWithData:"),
                s.objc.intern_selector("dictionaryWithContentsOfFile:"),
                s.ns_string("/app/not-logged-fixture.plist".into()),
            )
        };
        let duration = Duration::from_millis(100);
        assert!(state
            .lock()
            .unwrap()
            .finish_resource_phase_profile(duration)
            .is_none());
        state.lock().unwrap().begin_resource_phase_profile(true);
        assert!(
            matches!(reg.dispatch("objc_msgSend", [image_class, decode, 0x701, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem), Some(StubOutcome::Return(image)) if image != 0)
        );
        assert!(
            matches!(reg.dispatch("objc_msgSend", [dict_class, parse, path, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem), Some(StubOutcome::Return(dictionary)) if dictionary != 0)
        );
        for (ptr, width, height) in [(0, 2, 2), (0x1100, 1, 1), (0x3000, 1, 1)] {
            mem.write_u64(0x1000, ptr).unwrap();
            assert_eq!(
                reg.dispatch(
                    "glTexImage2D",
                    [0xde1, 0, 0x1908, width, height, 0, 0x1908, 0x1401],
                    0,
                    0,
                    0x1000,
                    &mut mem
                ),
                Some(StubOutcome::Return(0))
            );
        }
        let report = state
            .lock()
            .unwrap()
            .finish_resource_phase_profile(duration)
            .expect("actual hooked guest resource operations")
            .to_string();
        for marker in [
            format!("image_decode=1/1/1,in_bytes={png_len},rgba_bytes=4"),
            format!("plist=1/1/1,in_bytes={xml_len},rgba_bytes=0"),
            "texture_null=1/1/1,in_bytes=0,rgba_bytes=16".into(),
            "texture_data=2/1/2,in_bytes=4,rgba_bytes=4".into(),
        ] {
            assert!(report.contains(&marker), "{marker} missing from {report}");
        }
        assert!(!report.contains("not-logged"));
        state.lock().unwrap().begin_resource_phase_profile(true);
        assert!(state
            .lock()
            .unwrap()
            .finish_resource_phase_profile(duration)
            .is_none());
    }
    #[test]
    fn fast_live_spans_and_excess_timing_or_report_work_are_bounded() {
        use super::{Kind, Profiler, MAX_EARLY_REPORTS, MAX_LIVE_REPORTS, MAX_TIMED_PER_CLASS};
        let mut profiler = Profiler::default();
        let kind = Kind::TextureData;
        for i in 0..=u32::from(MAX_LIVE_REPORTS) {
            profiler.begin(false);
            let start = profiler.start(kind);
            assert_eq!(start.is_some(), i < u32::from(MAX_LIVE_REPORTS));
            profiler.record(kind, start, 8, 8, true);
            assert_eq!(
                profiler.finish(Duration::from_millis(40)).is_some(),
                i < u32::from(MAX_LIVE_REPORTS)
            );
        }
        for i in 0..=u32::from(MAX_EARLY_REPORTS) {
            profiler.begin(true);
            for j in 0..=MAX_TIMED_PER_CLASS {
                let started = profiler.start(kind);
                assert_eq!(
                    started.is_some(),
                    i < u32::from(MAX_EARLY_REPORTS) && j < MAX_TIMED_PER_CLASS
                );
                profiler.record(kind, started, 7, 0, false);
            }
            let report = profiler.finish(Duration::ZERO);
            if i < u32::from(MAX_EARLY_REPORTS) {
                let row = report.unwrap().rows[kind as usize];
                assert_eq!(
                    (row.calls, row.timed, row.input_bytes),
                    (
                        MAX_TIMED_PER_CLASS + 1,
                        MAX_TIMED_PER_CLASS,
                        7 * u64::from(MAX_TIMED_PER_CLASS + 1)
                    )
                );
            } else {
                assert!(report.is_none());
            }
        }
        let mut fast = Profiler::default();
        fast.begin(false);
        let started = fast.start(kind);
        fast.record(kind, started, 7, 0, false);
        assert!(fast.finish(Duration::from_millis(39)).is_none());
        fast.begin(false);
        assert!(
            fast.finish(Duration::from_millis(40)).is_none(),
            "prior calls must not leak"
        );
    }
}
