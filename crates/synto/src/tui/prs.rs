//! Background PR lookups: `gh` goes over the network, so it runs on its own
//! thread and the dashboard applies the results between key presses.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use synto_core::pr::{self, PrRef, PrState, Push};

/// How often PRs are looked up again when nothing new happened.
const INTERVAL: Duration = Duration::from_secs(60);

/// Branches nobody opens PRs from; looking them up only finds strangers' PRs.
const DEFAULT_BRANCHES: &[&str] = &["main", "master"];

/// One worker's inputs for a lookup.
pub struct Job {
    pub worker_id: i64,
    /// Branches the agent pushed, and the directory it pushed from.
    pub pushes: Vec<(PathBuf, Push)>,
    /// PRs already recorded, with whether they are still worth refreshing
    /// (merged ones never change again).
    pub known: Vec<(PrRef, bool)>,
}

/// A PR found for a worker, with its state when `gh` could fetch it.
pub struct Found {
    pub worker_id: i64,
    pub pr: PrRef,
    pub state: Option<PrState>,
}

pub struct PrWatcher {
    jobs: Sender<Vec<Job>>,
    results: Receiver<Vec<Found>>,
    busy: bool,
    last: Option<Instant>,
}

impl PrWatcher {
    pub fn start() -> Self {
        let (jobs, job_rx) = mpsc::channel::<Vec<Job>>();
        let (result_tx, results) = mpsc::channel();
        thread::spawn(move || {
            for batch in job_rx {
                if result_tx.send(look_up(batch)).is_err() {
                    return;
                }
            }
        });
        PrWatcher {
            jobs,
            results,
            busy: false,
            last: None,
        }
    }

    /// Whether a lookup is due: the first one, every [`INTERVAL`], or right
    /// away when `urgent` (a new PR appeared). Never while one is running.
    pub fn due(&self, urgent: bool) -> bool {
        !self.busy && (urgent || self.last.is_none_or(|at| at.elapsed() >= INTERVAL))
    }

    pub fn submit(&mut self, batch: Vec<Job>) {
        self.last = Some(Instant::now());
        if !batch.is_empty() && self.jobs.send(batch).is_ok() {
            self.busy = true;
        }
    }

    /// Results of the last lookup, once it has finished.
    pub fn poll(&mut self) -> Option<Vec<Found>> {
        match self.results.try_recv() {
            Ok(found) => {
                self.busy = false;
                Some(found)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.busy = false;
                None
            }
        }
    }
}

fn look_up(batch: Vec<Job>) -> Vec<Found> {
    let mut found = Vec::new();
    for job in batch {
        let mut prs = job.known;
        for (dir, push) in &job.pushes {
            if DEFAULT_BRANCHES.contains(&push.branch.as_str()) {
                continue;
            }
            let dir = Some(dir.as_path()).filter(|dir| dir.is_dir());
            let Ok(refs) = pr::find_for_branch(push.repo.as_deref(), dir, &push.branch) else {
                continue;
            };
            for pr in refs {
                if !prs.iter().any(|(known, _)| *known == pr) {
                    prs.push((pr, true));
                }
            }
        }
        for (pr, refresh) in prs {
            let state = refresh.then(|| pr::fetch_state(&pr).ok()).flatten();
            found.push(Found {
                worker_id: job.worker_id,
                pr,
                state,
            });
        }
    }
    found
}
