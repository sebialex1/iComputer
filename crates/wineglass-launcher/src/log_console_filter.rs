// Presentation only. LogTail still reads the original saved log unchanged.
const MAX_PENDING: usize = 4096;
const ROUTINE: &[&str] = &[
    "[bundle] resource indexed (decoding not checked): ",
    "[gles:present-summary] interval_ms=",
    "[wineglass:audio] WASAPI elapsed_ms=",
    "[wineglass:frame-stutter] guest publication interval_ms=",
    "[wineglass:frame-stutter] host app submission interval_ms=",
    "[wineglass:touch] guest received ",
];

#[derive(Default)]
pub(super) struct ConsoleFilter {
    pending: String,
    passthrough: bool,
}

impl ConsoleFilter {
    pub(super) fn push(&mut self, input: &str) -> String {
        let mut visible = String::new();
        for part in input.split_inclusive('\n') {
            let complete = part.ends_with('\n');
            if self.passthrough || self.pending.len().saturating_add(part.len()) > MAX_PENDING {
                // Unexpectedly large lines pass through, never losing their
                // suffix (which could contain the reason for an error).
                visible.push_str(&std::mem::take(&mut self.pending));
                visible.push_str(part);
                self.passthrough = !complete;
            } else {
                self.pending.push_str(part);
                if complete {
                    if !routine(&self.pending) {
                        visible.push_str(&self.pending);
                    }
                    self.pending.clear();
                }
            }
        }
        visible
    }

    pub(super) fn finish(&mut self) -> String {
        self.passthrough = false;
        std::mem::take(&mut self.pending)
    }
}

fn routine(line: &str) -> bool {
    if !ROUTINE.iter().any(|sig| line.starts_with(sig)) {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    ![
        "warn",
        "error",
        "fail",
        "panic",
        "fatal",
        "exit",
        "crash",
        "shutdown",
        "denied",
        "abort",
        "unsupported",
    ]
    .iter()
    .any(|important| lower.contains(important))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_known_noise_is_hidden_even_when_split_across_reads() {
        let mut filter = ConsoleFilter::default();
        assert_eq!(filter.push("[gles:present-"), "");
        assert_eq!(
            filter.push("summary] interval_ms=2000 frames=120\nWineglass started\n"),
            "Wineglass started\n"
        );
        assert_eq!(filter.push("[wineglass:audio] WASAPI elapsed_ms=42 WARN: endpoint failed\nWorker exit code: 0\n"),
                   "[wineglass:audio] WASAPI elapsed_ms=42 WARN: endpoint failed\nWorker exit code: 0\n");
        assert_eq!(
            filter.push("user-close lifecycle finished (2 callbacks)"),
            ""
        );
        assert_eq!(
            filter.finish(),
            "user-close lifecycle finished (2 callbacks)"
        );
    }
    #[test]
    fn very_long_and_unknown_lines_are_not_hidden() {
        let mut filter = ConsoleFilter::default();
        let long = format!("[wineglass:touch] guest received {}", "é".repeat(8192));
        let a = filter.push(&long);
        let b = filter.push(" ERROR\n[gles:present-summary] unknown kind\n");
        assert_eq!(
            a + b.as_str(),
            long + " ERROR\n[gles:present-summary] unknown kind\n"
        );
    }
}
