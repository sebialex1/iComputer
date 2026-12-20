//! Nonintrusive diagnostics for successful guest surface presentation.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_secs(2);
static LOG: OnceLock<Log> = OnceLock::new();

pub(super) fn note_present(batches: usize, width: f32, height: f32) {
    let log = LOG.get_or_init(|| Log {
        first_nonempty: AtomicBool::new(false),
        interval: std::env::var_os("WINEGLASS_GLES_PRESENT_SUMMARY")
            .is_some_and(|value| value == "1")
            .then(|| Mutex::new(Interval::default())),
    });

    // The launcher gives each guest its own process. Drawing another context
    // or an empty setup frame should not produce a new startup announcement.
    if batches != 0
        && !log.first_nonempty.load(Ordering::Relaxed)
        && log
            .first_nonempty
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        eprintln!("[gles] present {batches} batches on {width}x{height}");
    }
    // Quiet mode never reads the clock or takes the statistics lock.
    if let Some(interval) = &log.interval {
        let summary = interval.lock().unwrap().record(Instant::now(), batches);
        if let Some(summary) = summary {
            eprintln!(
                "[gles:present-summary] interval_ms={} frames={} batches={} max_batches={} latest_size={width}x{height}",
                summary.elapsed.as_millis(),
                summary.frames,
                summary.batches,
                summary.max_batches,
            );
        }
    }
}

struct Log {
    first_nonempty: AtomicBool,
    interval: Option<Mutex<Interval>>,
}

#[derive(Default)]
struct Interval {
    started: Option<Instant>,
    frames: u64,
    batches: u64,
    max_batches: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct Summary {
    elapsed: Duration,
    frames: u64,
    batches: u64,
    max_batches: usize,
}

impl Interval {
    fn record(&mut self, now: Instant, batches: usize) -> Option<Summary> {
        let elapsed = now.saturating_duration_since(*self.started.get_or_insert(now));
        self.frames = self.frames.saturating_add(1);
        self.batches = self.batches.saturating_add(batches as u64);
        self.max_batches = self.max_batches.max(batches);
        if elapsed < PERIOD {
            return None;
        }
        // Start a new interval at the actual report boundary, not the
        // previously scheduled time; a pause never emits catch-up reports.
        *self.started.as_mut().unwrap() = now;
        Some(Summary {
            elapsed,
            frames: std::mem::take(&mut self.frames),
            batches: std::mem::take(&mut self.batches),
            max_batches: std::mem::take(&mut self.max_batches),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{gles::Context, SceneNode};
    use std::process::Command;
    use wineglass_graphics::scene::{Draw, Vertex};

    // Run in a fresh test process so stderr and the once-per-app state can be
    // asserted without manipulating other tests' environment or log capture.
    #[test]
    #[ignore = "fixture invoked in a fresh process by the present log test"]
    fn present_worker() {
        let mut first = Context::default();
        first.fail(0x501);
        first.present((320., 200.));
        assert_eq!(first.error, 0x501);
        for n in 0..8 {
            let ctx = &mut first;
            let source = [
                Vertex {
                    pos: [0., 0.],
                    uv: [0., 0.],
                    color: [255; 4],
                },
                Vertex {
                    pos: [1., 0.],
                    uv: [1., 0.],
                    color: [255; 4],
                },
                Vertex {
                    pos: [0., 1.],
                    uv: [0., 1.],
                    color: [255; 4],
                },
            ];
            ctx.back.push(Draw {
                vertices: source.to_vec(),
                texture: None,
                sampler: None,
                resident: None,
                additive: false,
            });
            ctx.back_vertices = 3;
            ctx.present((320. + n as f32, 200.));
            // Every frame still replaces the retained scene and drains the back.
            let Some(SceneNode::Surface { frame, draws, .. }) = &ctx.front else {
                panic!("missing published scene");
            };
            assert_eq!(frame.width, 320. + n as f32);
            assert_eq!(draws.len(), 1);
            assert_eq!(draws[0].vertices, source);
            assert!(ctx.back.is_empty());
            assert_eq!(ctx.back_vertices, 0);
        }
        let mut another = Context::default();
        another.back.push(Draw {
            vertices: vec![
                Vertex {
                    pos: [0., 0.],
                    uv: [0., 0.],
                    color: [255; 4]
                };
                3
            ],
            texture: None,
            sampler: None,
            resident: None,
            additive: false,
        });
        another.present((801., 400.));
    }

    #[test]
    fn default_stderr_logs_the_first_useful_present_only() {
        let mut fixture = Command::new(std::env::current_exe().unwrap());
        fixture
            .args([
                "--exact",
                "gles::present_log::tests::present_worker",
                "--ignored",
                "--nocapture",
            ])
            .env_remove("WINEGLASS_GLES_PRESENT_SUMMARY");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            fixture.creation_flags(CREATE_NO_WINDOW);
        }
        let output = fixture
            .output()
            .expect("run the isolated presentation fixture");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "fixture did not run: {:?}",
            output.stdout,
        );
        let presents: Vec<_> = stderr
            .lines()
            .filter(|line| {
                line.starts_with("[gles] present") || line.starts_with("[gles:present-summary]")
            })
            .collect();
        assert_eq!(presents, ["[gles] present 1 batches on 320x200"]);
    }
    #[test]
    fn diagnostic_intervals_are_rate_limited_and_use_actual_frame_counts() {
        use super::{Duration, Instant, Interval, Summary, PERIOD};
        let now = Instant::now();
        let mut interval = Interval::default();
        assert_eq!(interval.record(now, 0), None);
        for _ in 0..120 {
            assert_eq!(interval.record(now + Duration::from_secs(1), 4), None);
        }
        assert_eq!(
            interval.record(now + PERIOD, 7),
            Some(Summary {
                elapsed: PERIOD,
                frames: 122,
                batches: 487,
                max_batches: 7
            })
        );
        assert_eq!(
            interval.record(now + PERIOD + Duration::from_millis(1), 1),
            None
        );
        assert_eq!(
            interval.record(now + Duration::from_secs(20), 2),
            Some(Summary {
                elapsed: Duration::from_secs(18),
                frames: 2,
                batches: 3,
                max_batches: 2
            })
        );
        assert_eq!(interval.record(now + Duration::from_secs(20), 4), None);
    }
}
