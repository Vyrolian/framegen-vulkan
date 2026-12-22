// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! One ordered deadline sequence per swapchain. All times use the same
//! monotonic nanosecond domain. Drivers and clocks stay in the transport.
mod feedback;

use core::cmp::{max, min};
pub use feedback::OutputId;
use feedback::Pending;

const OUTPUTS: usize = crate::plan::MAX + 1;
const MAX_WORK: u64 = 100_000_000;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub output_hz: f64,
    pub refresh_hz: f64,
    /// Includes the real output, even on history-only turns.
    pub outputs: usize,
    pub generation: bool,
    pub source_deadline_ns: Option<u64>,
}

#[derive(Debug)]
#[must_use]
pub struct Slot {
    submit_ns: u64,
    present_ns: u64,
    // Keep the actual allowance with the target that received it.
    lead: u64,
    refresh: u64,
    interval: u64,
    epoch: u64,
}

impl Slot {
    pub fn submit_ns(&self) -> u64 {
        self.submit_ns
    }

    pub fn present_ns(&self) -> u64 {
        self.present_ns
    }
}

#[derive(Default)]
struct Samples {
    window: [u64; 4],
    cursor: usize,
    populated: bool,
}

impl Samples {
    fn add(&mut self, ns: u64) {
        self.window[self.cursor] = ns;
        self.cursor = (self.cursor + 1) % self.window.len();
        self.populated = true;
    }

    fn peak(&self) -> Option<u64> {
        // Zero is valid work. An empty window has a different startup cost.
        self.populated.then(|| self.window.into_iter().fold(0, max))
    }
}

#[derive(Default)]
enum Restart {
    #[default]
    None,
    Cold,
    Measured(u64),
}

#[derive(Default)]
struct Estimator {
    samples: Samples,
    pending: Pending,
    restart: Restart,
    largest_batch: usize,
}

impl Estimator {
    fn pause(&mut self) {
        self.pending = Pending::default();
        if matches!(self.restart, Restart::None) {
            self.restart = self.samples.peak().map_or(Restart::Cold, Restart::Measured);
        }
    }

    fn measured(&mut self, outputs: usize, refresh: u64) -> u64 {
        if outputs > self.largest_batch {
            *self = Self {
                largest_batch: outputs,
                ..Self::default()
            };
        }
        let cold = min(MAX_WORK, 4 * refresh);
        if outputs > 1 {
            let reserve = match core::mem::take(&mut self.restart) {
                Restart::None => None,
                Restart::Cold => Some(cold),
                Restart::Measured(peak) => Some(max(peak, min(MAX_WORK, 2 * refresh))),
            };
            if let Some(ns) = reserve {
                self.samples = Samples::default();
                self.samples.add(ns);
            }
        }
        self.samples.peak().unwrap_or(cold)
    }
}

#[derive(Default)]
pub struct Timeline {
    last_present: Option<u64>,
    source: Option<u64>,
    last_arrival: Option<u64>,
    generation: bool,
    // Serial values can be reused after a feedback clock disconnect.
    epoch: u64,
    estimator: Estimator,
}

impl Timeline {
    /// Invalidate work learned in the old clock domain without revoking
    /// deadlines already given to the compositor.
    pub fn invalidate_readiness(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.estimator = Estimator::default();
    }

    pub fn disconnect(&mut self) {
        self.invalidate_readiness();
        self.source = None;
        self.last_arrival = None;
    }

    /// Call before scheduling the first output of an observed source batch.
    pub fn observe_source(&mut self, now_ns: u64, serial: u64) {
        if self.source == Some(serial) {
            return;
        }
        if let Some(last) = self.last_arrival {
            if now_ns <= last {
                self.invalidate_readiness();
            } else if now_ns - last > 1_000_000_000 {
                self.estimator.pause();
            }
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.source = Some(serial);
        self.last_arrival = Some(now_ns);
        self.estimator.pending.advance();
    }

    /// Invalid inputs cannot move the sequence or change the feedback window.
    pub fn schedule(&mut self, now_ns: u64, timing: Timing) -> Option<Slot> {
        let hz = 1.0..=1000.0;
        if !hz.contains(&timing.refresh_hz)
            || !hz.contains(&timing.output_hz)
            || !(1..=OUTPUTS).contains(&timing.outputs)
        {
            return None;
        }
        // Match duration<double> conversion, including truncation order.
        let period = |rate: f64| ((1.0 / rate) * 1_000_000_000.0) as u64;
        let refresh = period(timing.refresh_hz);
        let interval = period(timing.output_hz.min(timing.refresh_hz));
        let next = match self.last_present {
            Some(previous) => previous.checked_add(interval)?,
            None => now_ns,
        };
        let mut retain = false;
        let lead = if !timing.generation {
            0
        } else if self.source.is_none() {
            max(2 * refresh, interval * timing.outputs as u64)
        } else {
            // Reserve representable headroom before mutating the estimator.
            now_ns.checked_add(MAX_WORK)?;
            let measured = self.estimator.measured(timing.outputs, refresh);
            let shallow = self.estimator.pending.queued <= timing.outputs as u64;
            // Avoid accumulating a full refresh of dispatch slack on every
            // return from a presentation wait when the work already fits.
            retain = shallow
                && self.estimator.samples.populated
                && next > now_ns
                && next - now_ns >= measured;
            let reserve = if shallow { refresh } else { 3 * refresh };
            max(measured, min(reserve, MAX_WORK))
        };
        let present_ns = if retain {
            next
        } else {
            max(next, now_ns.checked_add(lead)?)
        };
        let submit = present_ns.saturating_sub(lead + refresh);
        let submit_ns = max(
            now_ns,
            min(submit, timing.source_deadline_ns.unwrap_or(u64::MAX)),
        );
        if !timing.generation && self.generation {
            self.invalidate_readiness();
            self.last_arrival = None;
        }
        self.generation = timing.generation;
        self.last_present = Some(present_ns);
        Some(Slot {
            submit_ns,
            present_ns,
            lead: min(lead, present_ns - now_ns),
            refresh,
            interval,
            epoch: self.epoch,
        })
    }

    /// Consumes the scheduled slot once the transport actually submits it.
    ///
    /// ```compile_fail,E0382
    /// use fgvk_policy::timeline::{Timeline, Slot, OutputId};
    /// fn duplicate(t: &mut Timeline, slot: Slot) {
    ///     t.submitted(slot, OutputId::Staged(1), 10);
    ///     t.submitted(slot, OutputId::Staged(2), 11);
    /// }
    /// ```
    pub fn submitted(&mut self, slot: Slot, id: OutputId, at_ns: u64) {
        if self.generation && self.source.is_some() && slot.epoch == self.epoch {
            self.estimator.pending.register(slot, id, at_ns);
        }
    }

    pub fn staged_feedback(&mut self, serial: u64, queue_end_ns: u64, received_ns: u64) {
        if let Some(work) = self
            .estimator
            .pending
            .staged(serial, queue_end_ns, received_ns)
        {
            self.estimator.samples.add(work);
        }
    }

    pub fn legacy_feedback(&mut self, id: u32, desired_ns: u64, earliest_ns: u64, margin_ns: i64) {
        if let Some(work) = self
            .estimator
            .pending
            .legacy(id, desired_ns, earliest_ns, margin_ns)
        {
            self.estimator.samples.add(work);
        }
    }
}
