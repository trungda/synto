//! `SYNTO_TRACE=1`: per-phase timings of the dashboard's refresh work,
//! appended to `$SYNTO_HOME/trace.log` (see `scripts/perf.sh`).

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

/// Times consecutive phases of one unit of work.
pub struct Trace {
    file: Option<File>,
    start: Instant,
    last: Instant,
    phases: Vec<(&'static str, f64)>,
}

impl Trace {
    /// Traces into `<home>/trace.log` when `SYNTO_TRACE` is set; otherwise
    /// every call is a no-op.
    pub fn new(home: &Path) -> Self {
        let file = std::env::var_os("SYNTO_TRACE")
            .filter(|value| !value.is_empty() && value != "0")
            .and_then(|_| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(home.join("trace.log"))
                    .ok()
            });
        let now = Instant::now();
        Trace {
            file,
            start: now,
            last: now,
            phases: Vec::new(),
        }
    }

    /// Starts timing a new unit of work.
    pub fn begin(&mut self) {
        self.start = Instant::now();
        self.last = self.start;
        self.phases.clear();
    }

    /// Ends the phase that started at the previous mark.
    pub fn mark(&mut self, phase: &'static str) {
        if self.file.is_none() {
            return;
        }
        let now = Instant::now();
        self.phases
            .push((phase, (now - self.last).as_secs_f64() * 1000.0));
        self.last = now;
    }

    /// Writes `<label> total=<ms> <phase>=<ms>...` for the unit of work,
    /// unless no phase was marked (nothing was due).
    pub fn end(&mut self, label: &str) {
        let Some(file) = &mut self.file else {
            return;
        };
        if self.phases.is_empty() {
            return;
        }
        let total = self.start.elapsed().as_secs_f64() * 1000.0;
        let mut line = format!("{label} total={total:.2}");
        for (phase, ms) in &self.phases {
            line.push_str(&format!(" {phase}={ms:.2}"));
        }
        let _ = writeln!(file, "{line}");
    }
}
