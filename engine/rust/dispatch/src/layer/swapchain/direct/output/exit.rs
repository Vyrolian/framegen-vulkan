// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Keeps the output workers out of the driver while the process ends.
//!
//! `exit` tears the driver down on the thread that calls it, and the other
//! threads run on. An application that returns from `main` with a live
//! swapchain would leave a worker inside of a driver that is already gone. So
//! the workers finish their jobs first, and from then on a submission returns
//! when its job is done: another library's exit handler can still present.
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst},
        Once,
    },
    thread,
    time::{Duration, Instant},
};

/// As every other wait for the end of a swapchain. Leaving a worker behind is
/// better than a process that does not end.
const LIMIT: Duration = Duration::from_nanos(super::super::TIMEOUT);

/// Only atomics: `exit` may run in a signal handler on any thread.
pub(super) struct Exit {
    ending: AtomicBool,
    jobs: AtomicUsize,
}

/// Counts one job from its submission until the worker is done with it, also
/// if the worker panics or never takes it.
pub(super) struct Job(&'static Exit);

impl Drop for Job {
    fn drop(&mut self) {
        self.0.jobs.fetch_sub(1, SeqCst);
    }
}

pub(super) static EXIT: Exit = Exit::new();

impl Exit {
    const fn new() -> Self {
        Self {
            ending: AtomicBool::new(false),
            jobs: AtomicUsize::new(0),
        }
    }

    pub fn job(&'static self) -> Job {
        self.jobs.fetch_add(1, SeqCst);
        Job(self)
    }

    pub fn ending(&self) -> bool {
        self.ending.load(SeqCst)
    }

    /// Call after a submission. Either it sees the end of the process here, or
    /// `end` sees its job.
    pub fn submitted(&self) {
        if self.ending() {
            self.settle(LIMIT);
        }
    }

    fn end(&self, limit: Duration) -> bool {
        self.ending.store(true, SeqCst);
        self.settle(limit)
    }

    fn settle(&self, limit: Duration) -> bool {
        let begun = Instant::now();
        while self.jobs.load(SeqCst) > 0 {
            if begun.elapsed() >= limit {
                return false;
            }
            thread::sleep(Duration::from_micros(250));
        }
        true
    }
}

static PROCESS: AtomicU32 = AtomicU32::new(0);

extern "C" fn leave() {
    // A forked child has the jobs of its parent, but not the workers.
    if PROCESS.load(SeqCst) == std::process::id() {
        EXIT.end(LIMIT);
    }
}

/// Handlers run in reverse order. The driver is loaded before the first worker
/// starts, so this one runs before any of the driver's.
pub(super) fn watch() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        PROCESS.store(std::process::id(), SeqCst);
        // SAFETY: the handler takes no arguments and does not unwind. If this
        // library is unloaded, the C library runs and forgets it before.
        unsafe { libc::atexit(leave) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaked() -> &'static Exit {
        Box::leak(Box::new(Exit::new()))
    }

    #[test]
    fn the_end_waits_for_running_jobs_and_gives_up_on_a_stuck_one() {
        let exit = leaked();
        assert!(exit.end(Duration::ZERO), "nothing runs");

        let exit = leaked();
        let job = exit.job();
        let worker = thread::spawn(move || {
            while !exit.ending() {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(5));
            drop(job);
        });
        assert!(exit.end(Duration::from_secs(60)));
        assert_eq!(exit.jobs.load(SeqCst), 0);
        worker.join().unwrap();

        let stuck = exit.job();
        assert!(!exit.end(Duration::from_millis(2)));
        drop(stuck);
        assert!(exit.end(Duration::ZERO));
    }

    #[test]
    fn a_submission_waits_for_its_job_only_once_the_process_ends() {
        let exit = leaked();
        let job = exit.job();
        exit.submitted();
        assert_eq!(exit.jobs.load(SeqCst), 1, "the caller goes on");

        exit.ending.store(true, SeqCst);
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            drop(job);
        });
        exit.submitted();
        assert_eq!(exit.jobs.load(SeqCst), 0, "the job was done first");
        worker.join().unwrap();
    }
}
