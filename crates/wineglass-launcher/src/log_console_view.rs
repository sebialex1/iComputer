//! Presentation-only state for the native Linux log window.
use super::filter::ConsoleFilter;
use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};
use wineglass_launcher::{LogTail, LogTarget};

const VISIBLE_LIMIT: usize = 128 * 1024;
const WAIT_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Waiting,
    Following,
    Finished,
    Missing,
    Unreadable(io::ErrorKind),
}

pub(super) struct LogView {
    dir: PathBuf,
    tail: LogTail,
    filter: ConsoleFilter,
    started: Instant,
    next_poll: Option<Instant>,
    visible: String,
    line_starts: Vec<usize>,
    status: Status,
}
impl LogView {
    pub(super) fn new(dir: PathBuf, target: LogTarget, now: Instant) -> Self {
        Self {
            dir,
            tail: LogTail::new(target),
            filter: ConsoleFilter::default(),
            started: now,
            next_poll: Some(now),
            visible: String::new(),
            line_starts: vec![],
            status: Status::Waiting,
        }
    }

    fn refresh(&mut self, now: Instant) -> Option<Duration> {
        let lines = match self.tail.poll(&self.dir) {
            Ok(lines) => lines,
            Err(error) => {
                let pending = self.filter.finish();
                self.append_output(&pending);
                self.status = Status::Unreadable(error.kind());
                return None;
            }
        };
        let filtered = self.filter.push(&lines);
        self.append_output(&filtered);
        if self.tail.attached() {
            if self.tail.drained() && self.tail.worker_finished() {
                let pending = self.filter.finish();
                self.append_output(&pending);
                self.status = Status::Finished;
                return None;
            }
            self.status = Status::Following;
        } else if now.saturating_duration_since(self.started) >= WAIT_LIMIT {
            self.status = Status::Missing;
            return None;
        }
        Some(Duration::from_millis(if lines.is_empty() {
            200
        } else {
            30
        }))
    }

    fn append_output(&mut self, input: &str) {
        if input.is_empty() {
            return;
        }
        self.visible.push_str(input);
        if self.visible.len() > VISIBLE_LIMIT {
            let mut cut = self.visible.len() - VISIBLE_LIMIT;
            while !self.visible.is_char_boundary(cut) {
                cut += 1;
            }
            self.visible.drain(..cut);
        }
        // Index only the bounded tail, not the file. The window lays out the
        // visible rows, even if a diagnostic produces thousands of tiny lines.
        self.line_starts.clear();
        if !self.visible.is_empty() {
            self.line_starts.push(0);
            self.line_starts.extend(
                self.visible
                    .match_indices('\n')
                    .map(|(index, _)| index + 1)
                    .filter(|index| *index < self.visible.len()),
            );
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn paint(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if self.next_poll.is_some_and(|at| now >= at) {
            self.next_poll = self.refresh(now).and_then(|delay| now.checked_add(delay));
        }
        if let Some(at) = self.next_poll {
            ctx.request_repaint_after(at.saturating_duration_since(now));
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let status = match self.status {
                Status::Waiting => "Waiting for this game's log…".to_owned(),
                Status::Following => "Live game log".to_owned(),
                Status::Finished => "Game exited".to_owned(),
                Status::Missing => "No log was created for this launch".to_owned(),
                Status::Unreadable(kind) => format!("Could not read this launch’s log: {kind}"),
            };
            ui.strong(status);
            ui.label("Closing this window will not close the game.");
            ui.separator();
            let height = ui.text_style_height(&egui::TextStyle::Monospace);
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::both().stick_to_bottom(true).show_rows(
                ui,
                height,
                self.line_starts.len(),
                |ui, rows| {
                    for i in rows {
                        let end = self
                            .line_starts
                            .get(i + 1)
                            .copied()
                            .unwrap_or(self.visible.len());
                        let line = self.visible[self.line_starts[i]..end].trim_end_matches('\n');
                        ui.add(egui::Label::new(egui::RichText::new(line).monospace()).extend());
                    }
                },
            );
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "wineglass-log-view-fixture-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            assert_eq!(self.0.parent(), Some(std::env::temp_dir().as_path()));
            assert!(self
                .0
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("wineglass-log-view-fixture-"));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn follows_exact_launch_then_retains_filtered_final_output() {
        let home = Fixture::new();
        let now = Instant::now();
        let target = LogTarget {
            pid: 41,
            started_ms: 100,
        };
        fs::write(home.0.join("launch-99-41.log"), "stale log\n").unwrap();
        fs::write(home.0.join("launch-101-42.log"), "other PID\n").unwrap();
        let mut view = LogView::new(home.0.clone(), target, now);
        assert!(view.refresh(now).is_some());
        assert_eq!(view.status, Status::Waiting);
        assert!(view.visible.is_empty());
        let target_path = home.0.join("launch-120-41.log");
        let mut worker = fs::File::create(&target_path).unwrap();
        let start = b"Wineglass started\n[gles:present-summary] interval_ms=2000 frames=120\n\x1b[31mfirst update\x1b[0m\n";
        worker.write_all(start).unwrap();
        assert!(view.refresh(now).is_some());
        assert_eq!(view.status, Status::Following);
        assert_eq!(view.visible, "Wineglass started\nfirst update\n");
        let end = b"Worker exit status: 0\n";
        worker.write_all(end).unwrap();
        assert!(
            view.refresh(now).is_some(),
            "drain the worker before stopping"
        );
        assert!(view.refresh(now).is_none());
        assert_eq!(view.status, Status::Finished);
        assert!(view.visible.ends_with("Worker exit status: 0\n"));
        assert_eq!(
            fs::read(target_path).unwrap(),
            [start.as_slice(), end].concat()
        );
    }

    #[test]
    fn missing_session_log_stops_waiting_without_guessing_another_file() {
        let home = Fixture::new();
        let now = Instant::now();
        let target = LogTarget {
            pid: 41,
            started_ms: 100,
        };
        fs::write(home.0.join("launch-99-41.log"), "stale log\n").unwrap();
        let mut view = LogView::new(home.0.clone(), target, now);
        assert!(view.refresh(now).is_some());
        assert!(view.refresh(now + Duration::from_secs(31)).is_none());
        assert_eq!(view.status, Status::Missing);
        assert!(view.visible.is_empty());
    }

    #[test]
    fn visible_output_is_bounded_and_valid_utf8() {
        let home = Fixture::new();
        let now = Instant::now();
        let target = LogTarget {
            pid: 41,
            started_ms: 100,
        };
        let mut view = LogView::new(home.0.clone(), target, now);
        let chunk = "é".repeat(8192);
        for _ in 0..30 {
            view.append_output(&chunk);
        }
        view.append_output("\nlatest line\n");
        assert!(view.visible.len() <= 128 * 1024);
        assert!(view.visible.ends_with("\nlatest line\n"));
        assert!(view.visible.starts_with('é'));
    }

    #[test]
    fn native_panel_shows_important_lines_not_filtered_routine_output() {
        let home = Fixture::new();
        let now = Instant::now();
        let target = LogTarget {
            pid: 53,
            started_ms: 100,
        };
        fs::write(
            home.0.join("launch-102-53.log"),
            b"[gles:present-summary] interval_ms=1\nFixture: render failure\n",
        )
        .unwrap();
        let mut view = LogView::new(home.0.clone(), target, now);
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 360.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| view.paint(ctx));
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Live game log"), "{labels:?}");
        assert!(labels.contains(&"Fixture: render failure"), "{labels:?}");
        assert!(!labels.iter().any(|label| label.contains("present-summary")));
    }
}
