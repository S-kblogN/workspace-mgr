//! Sparse progress lines for operations that can run for many minutes.
//!
//! A long publication is usually watched through a pipe by an agent, so the
//! lines do not depend on a terminal. They go to stderr, never into a report,
//! and the first one waits a full interval: an operation that finishes
//! promptly prints nothing.
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct Progress {
    label: String,
    total: usize,
    last: Instant,
}

impl Progress {
    pub(crate) fn new(label: impl Into<String>, total: usize) -> Self {
        Self {
            label: label.into(),
            total,
            last: Instant::now(),
        }
    }

    /// Reports `done` of the total when the interval has passed.
    pub(crate) fn tick(&mut self, done: usize) {
        if let Some(line) = self.due(done, Instant::now()) {
            eprintln!("{line}");
        }
    }

    fn due(&mut self, done: usize, now: Instant) -> Option<String> {
        if now.duration_since(self.last) < INTERVAL {
            return None;
        }
        self.last = now;
        Some(format!(
            "workspace-mgr: {}: {done}/{}",
            self.label, self.total
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_operation_is_silent_and_a_long_one_reports_once_per_interval() {
        let start = Instant::now();
        let mut progress = Progress::new("archive copy task", 3);
        progress.last = start;
        assert_eq!(progress.due(1, start + INTERVAL / 2), None);
        assert_eq!(
            progress.due(2, start + INTERVAL).as_deref(),
            Some("workspace-mgr: archive copy task: 2/3")
        );
        assert_eq!(progress.due(3, start + INTERVAL + INTERVAL / 2), None);
    }
}
