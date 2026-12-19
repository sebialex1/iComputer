//! Bounded, opt-in performance measurements for a live guest display batch.
//! No instructions/registers or import argument contents are logged.
use std::fmt;
use std::time::{Duration, Instant};

pub(super) const STRIDE: u64 = 2048;
const MAX_PC_SAMPLES: u32 = 32_768;
const MAX_PAGES: usize = 32;
const MAX_REPORTED_PAGES: usize = 5;
const MAX_REPORTED_BATCHES: u16 = 96;
const MAX_TIMED_PER_CLASS: u32 = 1024;
const SLOW: Duration = Duration::from_millis(40);
const CLASSES: [&str; 4] = ["gles", "audio", "resource", "other"];

#[derive(Clone, Copy, Default)]
struct Page {
    addr: u64,
    count: u32,
    error: u32,
}

#[derive(Clone, Copy, Default)]
struct Dispatch {
    calls: u32,
    timed: u32,
    total: Duration,
    max: Duration,
}

/// Start/end directly around the existing host dispatch, excluding guest
/// continuations, which remain part of the instruction samples.
pub(super) struct DispatchProbe {
    class: usize,
    started: Instant,
}

pub(super) struct Profile {
    start_steps: Option<u64>,
    reports: u16,
    samples: u32,
    samples_limited: bool,
    pages: [Page; MAX_PAGES],
    dispatch: [Dispatch; CLASSES.len()],
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            start_steps: None,
            reports: 0,
            samples: 0,
            samples_limited: false,
            pages: [Page::default(); MAX_PAGES],
            dispatch: [Dispatch::default(); CLASSES.len()],
        }
    }
}

impl Profile {
    pub(super) fn begin(&mut self, steps: u64) {
        if self.reports >= MAX_REPORTED_BATCHES {
            return;
        }
        self.start_steps = Some(steps);
        self.samples = 0;
        self.samples_limited = false;
        self.pages.fill(Page::default());
        self.dispatch.fill(Dispatch::default());
    }

    pub(super) fn sample_pc(&mut self, pc: u64) {
        if self.start_steps.is_none() {
            return;
        }
        if self.samples == MAX_PC_SAMPLES {
            self.samples_limited = true;
            return;
        }
        self.samples += 1;
        let addr = pc & !0xfff;
        let mut least = 0;
        for i in 0..MAX_PAGES {
            let below = &self.pages[i];
            if below.count != 0 && below.addr == addr {
                self.pages[i].count += 1;
                return;
            }
            if below.count < self.pages[least].count {
                least = i;
            }
        }
        // Space-Saving heavy hitters: new pages can still overtake old
        // samples without allocating or claiming an exact count on overflow.
        let error = self.pages[least].count;
        self.pages[least] = Page {
            addr,
            count: error + 1,
            error,
        };
    }

    pub(super) fn start_dispatch(&mut self, name: &str) -> Option<DispatchProbe> {
        self.start_steps?;
        let class = dispatch_class(name);
        let row = &mut self.dispatch[class];
        row.calls = row.calls.saturating_add(1);
        // Keep exact occurrence counts after the timing budget is exhausted.
        (row.timed < MAX_TIMED_PER_CLASS).then(|| DispatchProbe {
            class,
            started: Instant::now(),
        })
    }

    pub(super) fn finish_dispatch(&mut self, p: DispatchProbe) {
        self.record_dispatch(p.class, p.started.elapsed());
    }

    fn record_dispatch(&mut self, class: usize, duration: Duration) {
        let row = &mut self.dispatch[class];
        row.timed += 1;
        row.total += duration;
        row.max = row.max.max(duration);
    }

    pub(super) fn finish(&mut self, elapsed: Duration, steps: u64) -> Option<SlowCallbackReport> {
        let start = self.start_steps.take()?;
        if elapsed < SLOW {
            return None;
        }
        self.reports += 1;
        let mut ranked = self.pages;
        ranked.sort_unstable_by_key(|row| (std::cmp::Reverse(row.count), row.addr));
        let pages = ranked
            .into_iter()
            .take(MAX_REPORTED_PAGES)
            .filter(|row| row.count != 0)
            .map(|row| (row.addr, row.count, row.error))
            .collect();
        Some(SlowCallbackReport {
            steps: steps.saturating_sub(start),
            elapsed,
            samples: self.samples,
            samples_limited: self.samples_limited,
            pages,
            dispatch: self.dispatch,
        })
    }
}

/// Diagnostic aggregate for a single slow guest display callback batch.
pub struct SlowCallbackReport {
    steps: u64,
    elapsed: Duration,
    samples: u32,
    samples_limited: bool,
    pages: Vec<(u64, u32, u32)>,
    dispatch: [Dispatch; CLASSES.len()],
}

impl fmt::Display for SlowCallbackReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        write!(
            f,
            "elapsed_ms={:.2} steps={} pc_stride={STRIDE} pc_samples={} pc_limited={} hot_pages=[",
            ms(self.elapsed),
            self.steps,
            self.samples,
            self.samples_limited,
        )?;
        for (i, &(page, count, error)) in self.pages.iter().enumerate() {
            if i != 0 {
                write!(f, ",")?;
            }
            if error == 0 {
                write!(f, "{page:#x}:{count}")?;
            } else {
                write!(f, "{page:#x}:{}..{count}", count - error)?;
            }
        }
        write!(f, "] dispatch=[")?;
        for (i, r) in self.dispatch.iter().enumerate() {
            if i != 0 {
                write!(f, ",")?;
            }
            write!(
                f,
                "{}:{}/{}@{:.2}ms(max {:.2}ms)",
                CLASSES[i],
                r.timed,
                r.calls,
                ms(r.total),
                ms(r.max),
            )?;
        }
        write!(f, "]")
    }
}

fn dispatch_class(name: &str) -> usize {
    let name = name.trim_start_matches('_');
    let api_prefix = |p: &str| {
        name.strip_prefix(p)
            .and_then(|tail| tail.as_bytes().first())
            .is_some_and(u8::is_ascii_uppercase)
    };
    if api_prefix("gl") || api_prefix("EAGL") {
        0
    } else if api_prefix("Audio") || api_prefix("AVAudio") || api_prefix("al") || api_prefix("alc")
    {
        1
    } else if name.starts_with("CGImage")
        || name.starts_with("CGDataProvider")
        || name.starts_with("gz")
        || matches!(
            name,
            "fopen" | "fread" | "fclose" | "read" | "mmap" | "inflate" | "uncompress"
        )
    {
        2
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_callback_profile_ignores_fast_batches_and_resets_pc_samples() {
        let mut p = Profile::default();
        p.begin(1_000);
        p.sample_pc(0x7000);
        assert!(p.finish(Duration::from_millis(39), 2_000).is_none());
        p.begin(2_000);
        for pc in [0x1000, 0x1ffc, 0x1004, 0x2024] {
            p.sample_pc(pc);
        }
        let r = p.finish(Duration::from_millis(40), 10_000).unwrap();
        assert_eq!(r.steps, 8_000);
        assert_eq!(r.pages, [(0x1000, 3, 0), (0x2000, 1, 0)]);
    }

    #[test]
    fn slow_callback_profile_caps_page_and_dispatch_work_and_keeps_real_counts() {
        let mut p = Profile::default();
        p.begin(0);
        for n in 0..MAX_PC_SAMPLES {
            p.sample_pc(if n < 128 { (n as u64) << 12 } else { 0x9990 });
        }
        p.sample_pc(0x7000);
        for _ in 0..MAX_TIMED_PER_CLASS + 8 {
            if let Some(probe) = p.start_dispatch("_glReadPixels") {
                assert_eq!(probe.class, 0);
                p.record_dispatch(0, Duration::from_micros(20));
            }
        }
        let audio = p.start_dispatch("AudioQueueOfflineRender").unwrap();
        assert_eq!(audio.class, 1);
        p.record_dispatch(1, Duration::from_millis(6));
        let r = p.finish(Duration::from_millis(50), 50_000).unwrap();
        assert_eq!(r.samples, MAX_PC_SAMPLES);
        assert!(r.samples_limited);
        assert_eq!(r.pages[0].0, 0x9000);
        assert!(r.pages[0].1 - r.pages[0].2 >= MAX_PC_SAMPLES - 128);
        assert_eq!(r.dispatch[0].calls, MAX_TIMED_PER_CLASS + 8);
        assert_eq!(r.dispatch[0].timed, MAX_TIMED_PER_CLASS);
        assert_eq!(
            r.dispatch[0].total,
            Duration::from_micros(20 * u64::from(MAX_TIMED_PER_CLASS))
        );
        assert_eq!(r.dispatch[1].max, Duration::from_millis(6));
        assert!(r.to_string().contains("audio:1/1@6.00ms(max 6.00ms)"));
        for _ in 1..MAX_REPORTED_BATCHES {
            p.begin(0);
            assert!(p.finish(Duration::from_millis(40), 10).is_some());
        }
        p.begin(0);
        assert!(p.finish(Duration::from_millis(40), 10).is_none());
    }

    #[test]
    fn slow_callback_profile_machine_wires_instruction_samples_and_real_dispatch() {
        use super::super::{CpuState, Machine};
        use crate::stubs::StubOutcome;
        use crate::{stub_handler, GuestMemory, ResolvedImport, StubRegistry};
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(0x3000, 0x1000);
        for (i, word) in [0xa9bf_7bfd, 0x9400_01ff, 0xa8c1_7bfd, 0xd65f_03c0]
            .into_iter()
            .enumerate()
        {
            mem.write_u32(0x1000 + (i * 4) as u64, word).unwrap();
        }
        let mut registry = StubRegistry::new();
        registry.register("glSample", stub_handler(|_, _, _| StubOutcome::Return(7)));
        let mut machine = Machine::new(
            CpuState::new(0x1000, 0x4000),
            mem,
            registry,
            vec![ResolvedImport {
                name: "_glSample".into(),
                library: None,
                stub_addr: 0x1800,
                known: true,
            }],
        );
        machine.steps = STRIDE - 1;
        machine.begin_display_callback_profile();
        assert_eq!(
            machine.call_guest_callback(0x1000, &[], &[], 12).unwrap(),
            7
        );
        assert!(machine
            .end_display_callback_profile(Duration::from_millis(41))
            .is_none());
        machine.set_display_callback_profiling(true);
        machine.steps = STRIDE - 1;
        machine.begin_display_callback_profile();
        assert_eq!(
            machine.call_guest_callback(0x1000, &[], &[], 12).unwrap(),
            7
        );
        let r = machine
            .end_display_callback_profile(Duration::from_millis(41))
            .unwrap();
        assert_eq!(r.steps, 4);
        assert_eq!(r.pages, [(0x1000, 1, 0)]);
        assert_eq!(r.dispatch[0].calls, 1);
        assert_eq!(r.dispatch[0].timed, 1);
        assert!(machine
            .end_display_callback_profile(Duration::from_millis(41))
            .is_none());
    }
}
