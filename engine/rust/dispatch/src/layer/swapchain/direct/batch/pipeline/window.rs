// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2027 Vyrolian
//! Grant one submission per set between consecutive WSI images on RADV.
//! Never wait for a game that hasn't already reached its submission.
use std::sync::{Condvar, Mutex};

#[derive(Default, Debug, PartialEq, Eq)]
enum Phase {
    #[default]
    Closed,
    Pending,
    Waiting,
    Submitting,
}

#[derive(Default)]
pub(super) struct Window {
    phase: Mutex<Phase>,
    changed: Condvar,
}

/// Return the worker's permission on either success or failure. No lock is
/// held while recording or submitting GPU work.
pub(super) struct Submission<'a>(&'a Window);

impl Drop for Submission<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Window {
    /// The producer cannot recycle this set until the worker has replied.
    pub fn arm(&self) {
        let mut phase = self.phase.lock().unwrap();
        debug_assert_eq!(*phase, Phase::Closed);
        *phase = Phase::Pending;
    }

    /// Called after a generated present returns, before acquiring the next
    /// image. An absent producer must never hold up that acquisition.
    pub fn offer(&self) {
        let mut phase = self.phase.lock().unwrap();
        if *phase == Phase::Waiting {
            *phase = Phase::Submitting;
            self.changed.notify_one();
            drop(
                self.changed
                    .wait_while(phase, |p| *p == Phase::Submitting)
                    .unwrap(),
            );
        }
    }

    /// Missing every offer, skipped outputs or a failed present all fall back to
    /// waiting for the end of the packet. Only the worker can grant entry.
    pub fn enter(&self, eligible: bool) -> Option<Submission<'_>> {
        let mut phase = self.phase.lock().unwrap();
        if eligible && *phase == Phase::Pending {
            *phase = Phase::Waiting;
        }
        let phase = self
            .changed
            .wait_while(phase, |p| matches!(*p, Phase::Waiting | Phase::Pending))
            .unwrap();
        if *phase == Phase::Submitting {
            Some(Submission(self))
        } else {
            None
        }
    }

    pub fn close(&self) {
        *self.phase.lock().unwrap() = Phase::Closed;
        self.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        thread,
    };

    fn wait_for_producer(window: &Window) {
        while *window.phase.lock().unwrap() != Phase::Waiting {
            thread::yield_now();
        }
    }

    #[test]
    fn only_a_waiting_producer_can_submit_before_the_real_acquire() {
        let window = Window::default();
        let submitted = AtomicBool::new(false);
        window.arm();
        thread::scope(|s| {
            s.spawn(|| {
                let _submission = window.enter(true).expect("worker granted this submission");
                submitted.store(true, Ordering::Release);
            });
            wait_for_producer(&window);
            window.offer();
            assert!(submitted.load(Ordering::Acquire));
        });
        window.close();
        window.arm();
        // A producer arriving after the offer must wait for the real present.
        window.offer();
        thread::scope(|s| {
            let late = s.spawn(|| window.enter(true).is_none());
            wait_for_producer(&window);
            window.close();
            assert!(late.join().unwrap());
        });
    }

    #[test]
    fn a_late_producer_can_use_a_later_gap_only_once() {
        let window = Window::default();
        window.arm();
        window.offer();
        thread::scope(|s| {
            let producer = s.spawn(|| window.enter(true).is_some());
            wait_for_producer(&window);
            window.offer();
            assert!(producer.join().unwrap());
        });
        window.offer();
        assert!(*window.phase.lock().unwrap() == Phase::Closed);
        assert!(window.enter(true).is_none());
    }

    #[test]
    fn dropped_or_skipped_pair_releases_a_waiter_without_a_grant() {
        let window = Window::default();
        window.arm();
        thread::scope(|s| {
            let pending = s.spawn(|| window.enter(true).is_none());
            wait_for_producer(&window);
            window.close();
            assert!(pending.join().unwrap());
        });
        assert!(window.enter(true).is_none());
    }
}
