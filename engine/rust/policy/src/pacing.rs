// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! The source cap, and output times inside its interval. The caller supplies
//! monotonic nanoseconds and performs all waits.
use crate::source::{Deadline, RateChange, SourceClock};

const MAX_OUTPUTS: usize = crate::plan::MAX + 1;

/// Evenly spaced output times. The last one belongs to the real frame.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct OutputBatch {
    first: u64,
    interval: u64,
    count: usize,
}

impl OutputBatch {
    fn new(first: u64, interval: u64, count: usize) -> Option<Self> {
        first.checked_add(interval * (count - 1) as u64)?;
        Some(Self {
            first,
            interval,
            count,
        })
    }

    fn last(&self) -> u64 {
        self.first + self.interval * (self.count - 1) as u64
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        (0..self.count).map(|i| self.first + self.interval * i as u64)
    }
}

/// The last batch that was spaced inside the cap.
#[derive(Clone, Copy)]
struct Tail {
    hz: f64,
    at: u64,
}

#[derive(Default)]
pub struct Pacer {
    clock: SourceClock,
    tail: Option<Tail>,
}

fn period(hz: f64) -> u64 {
    ((1.0 / hz) * 1e9) as u64
}

impl Pacer {
    /// The next batch does not continue the one before.
    pub fn reset_outputs(&mut self) {
        self.tail = None;
    }

    pub fn cap(&mut self, now_ns: u64, hz: f64, change: RateChange) -> Deadline {
        let old = self.clock.rate();
        let deadline = self.clock.schedule(now_ns, hz, change);
        match self.clock.rate() {
            None if old.is_some() => *self = Self::default(),
            None => self.reset_outputs(),
            rate if old.is_none() || old != rate && change == RateChange::Restart => {
                self.reset_outputs()
            }
            _ => {}
        }
        deadline
    }

    /// Outputs at `hz` inside the cap's interval. The last one is due at the
    /// deadline, or continues the batch before. None is a batch that is
    /// ready one output too late for that.
    pub fn capped(
        &mut self,
        ready_ns: u64,
        deadline_ns: u64,
        hz: f64,
        count: usize,
    ) -> Option<OutputBatch> {
        let previous = self.tail.take();
        if !(1.0..=1000.0).contains(&hz) || !(2..=MAX_OUTPUTS).contains(&count) {
            return None;
        }
        let source = period(self.clock.rate()?);
        let interval = period(hz);
        let span = interval * (count - 1) as u64;
        if span >= source {
            return None;
        }
        // A synthetic test clock can start at zero, before a nominal first
        // slot.
        let deadline = i128::from(deadline_ns);
        let interval_ns = i128::from(interval);
        let mut first = deadline - i128::from(span);
        if let Some(tail) = previous.filter(|tail| tail.hz == hz) {
            let next = i128::from(tail.at) + interval_ns;
            if next > deadline - i128::from(source) {
                first = first.max(next);
            }
        }
        let first = first.max(i128::from(ready_ns));
        if first >= deadline + interval_ns {
            return None;
        }
        let first = u64::try_from(first).ok()?;
        if previous.is_some_and(|tail| first <= tail.at) {
            return None;
        }
        let batch = OutputBatch::new(first, interval, count)?;
        self.tail = Some(Tail {
            hz,
            at: batch.last(),
        });
        Some(batch)
    }
}

#[cfg(kani)]
mod proofs;
