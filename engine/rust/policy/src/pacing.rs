// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
//! Application cadence, output ownership and retained batch phase.
//! The transport supplies monotonic nanoseconds and performs actual waits.
mod cadence;
use crate::source::{Deadline, RateChange, SourceClock};
use cadence::{Cadence, WINDOW};

const MAX_OUTPUTS: usize = crate::plan::MAX + 1;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Observation {
    Inactive,
    Direct { outputs: usize },
    Released,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Start {
    Chained,
    JustInTime,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Delivery {
    Synchronous,
    Detached(Start),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum CapMode {
    Fixed,
    DetachedFixed,
    Target,
}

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

    pub fn interval_ns(&self) -> u64 {
        self.interval
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = u64> + DoubleEndedIterator + '_ {
        (0..self.count).map(|i| self.first + self.interval * i as u64)
    }

    pub fn real_ns(&self) -> u64 {
        self.first + self.interval * (self.count - 1) as u64
    }
}

#[derive(Default)]
struct Retained {
    count: usize,
    tail: u64,
    hold: u64,
    suppress: usize,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Detached(Retained),
    Capped {
        hz: f64,
        tail: u64,
    },
}

#[derive(Default)]
pub struct Pacer {
    clock: SourceClock,
    cadence: Cadence,
    phase: Phase,
}

fn period(hz: f64) -> u64 {
    ((1.0 / hz) * 1e9) as u64
}

impl Pacer {
    pub fn reset_outputs(&mut self) {
        self.phase = Phase::Idle;
    }

    pub fn cap(&mut self, now_ns: u64, hz: f64, change: RateChange) -> Deadline {
        let old = self.clock.rate();
        let deadline = self.clock.schedule(now_ns, hz, change);
        match self.clock.rate() {
            None if old.is_some() => *self = Self::default(),
            None if !matches!(self.phase, Phase::Detached(_)) => self.reset_outputs(),
            Some(rate) if old != Some(rate) => {
                self.cadence.cap = Default::default();
                if old.is_none() || change == RateChange::Restart {
                    self.reset_outputs();
                }
            }
            _ => {}
        }
        deadline
    }

    pub fn observe(&mut self, now_ns: u64, observation: Observation) {
        self.cadence.observe(
            now_ns,
            observation,
            self.clock.rate().map(period),
            &mut self.phase,
        );
    }

    pub fn learned_period_ns(&self) -> Option<u64> {
        (self.cadence.period > 0).then_some(self.cadence.period)
    }

    /// None denotes an unpaced turn. Keep evidence of the last paced route.
    pub fn output_wait(&mut self, ns: u64, paced: Option<Delivery>) {
        self.cadence.waits.total = ns;
        let detached = matches!(paced, Some(Delivery::Detached(_)));
        if !detached && matches!(self.phase, Phase::Detached(_)) {
            self.reset_outputs();
        }
        if paced.is_some() {
            self.cadence.detached = detached;
        }
    }

    pub fn acquire_wait(&mut self, ns: u64) {
        let w = &mut self.cadence.waits;
        w.total = w.total.saturating_add(ns);
        w.acquire = w.acquire.saturating_add(ns);
    }

    pub fn completion_wait(&mut self, ns: u64) {
        let w = &mut self.cadence.waits;
        w.total = w.total.saturating_add(ns);
        w.completion = ns > 0;
    }

    pub fn readiness_ns(&self, now_ns: u64, count: usize, delivery: Delivery) -> u64 {
        let c = &self.cadence;
        let Some(elapsed) = c.at.and_then(|at| now_ns.checked_sub(at)) else {
            return 0;
        };
        let synchronous = delivery == Delivery::Synchronous;
        if c.interrupted
            || !(1..=MAX_OUTPUTS).contains(&count)
            || (c.cap.owns && (synchronous || !c.detached))
        {
            return 0;
        }
        let span = if synchronous {
            c.period / count as u64 * (count - 1) as u64
        } else {
            0
        };
        (c.period - span).saturating_sub(elapsed).min(50_000_000)
    }

    pub fn ready(&mut self, now_ns: u64, count: usize, delivery: Delivery) -> Option<OutputBatch> {
        let period = if self.readiness_ns(now_ns, count, delivery) > 0 {
            self.cadence.period
        } else {
            0
        };
        self.space(now_ns, period, count, delivery)
    }

    pub fn released(
        &mut self,
        now_ns: u64,
        cap_interval_ns: u64,
        count: usize,
        start: Start,
    ) -> Option<OutputBatch> {
        let period = if self.cadence.qualified && !self.cadence.interrupted {
            cap_interval_ns.max(self.cadence.period)
        } else {
            cap_interval_ns
        };
        self.space(now_ns, period, count, Delivery::Detached(start))
    }

    fn space(
        &mut self,
        now: u64,
        period: u64,
        count: usize,
        delivery: Delivery,
    ) -> Option<OutputBatch> {
        let previous = core::mem::take(&mut self.phase);
        if !(2..=MAX_OUTPUTS).contains(&count) {
            return None;
        }
        let interval = period / count as u64;
        if !(1_000_000..=1_000_000_000).contains(&interval) {
            return None;
        }
        let Delivery::Detached(start) = delivery else {
            return OutputBatch::new(now, interval, count);
        };
        let mut hold = 0;
        let mut suppress = 0;
        if let Phase::Detached(p) = previous {
            if count == p.count {
                suppress = p.suppress;
                if start == Start::Chained {
                    if suppress > 0 {
                        suppress -= 1;
                    } else {
                        let ahead = p.tail.checked_add(interval)?.saturating_sub(now);
                        if ahead >= interval {
                            suppress = 2 * WINDOW;
                        } else {
                            hold = ahead.min(interval - interval / 4);
                        }
                    }
                }
            }
        }
        let batch = OutputBatch::new(now.checked_add(hold)?, interval, count)?;
        self.phase = Phase::Detached(Retained {
            count,
            tail: batch.real_ns(),
            hold,
            suppress,
        });
        Some(batch)
    }

    /// The worker reports zero shift for just-in-time delivery.
    pub fn complete(&mut self, last_ns: u64, shift_ns: i64) {
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Capped { tail, .. } => *tail = tail.saturating_add_signed(shift_ns),
            Phase::Detached(p) => {
                p.tail = p.tail.saturating_add_signed(shift_ns);
                if last_ns.saturating_sub(p.tail) > self.cadence.period / (2 * p.count) as u64 {
                    p.tail = last_ns;
                }
            }
        }
    }

    pub fn capped(
        &mut self,
        ready_ns: u64,
        deadline_ns: u64,
        hz: f64,
        count: usize,
        mode: CapMode,
    ) -> Option<OutputBatch> {
        let previous = core::mem::take(&mut self.phase);
        if !(1.0..=1000.0).contains(&hz)
            || !(1..=MAX_OUTPUTS).contains(&count)
            || (count == 1 && mode != CapMode::Target)
        {
            return None;
        }
        let source = period(self.clock.rate()?);
        let interval = period(hz);
        let span = interval * (count - 1) as u64;
        if span >= source {
            return None;
        }
        // A synthetic test clock can start at zero, before a nominal first
        // slot. A detached Fixed batch may still rephase at readiness.
        let latest = i128::from(deadline_ns) - i128::from(span);
        let mut first = latest;
        let detached = mode == CapMode::DetachedFixed;
        if let Phase::Capped { hz: old, tail } = previous {
            let next = i128::from(tail) + i128::from(interval);
            if hz == old && next > i128::from(deadline_ns) - i128::from(source) {
                first = if detached {
                    next.max(latest)
                } else {
                    next.min(latest)
                };
            }
        }
        if detached {
            first = first.max(i128::from(ready_ns));
            if first >= i128::from(deadline_ns) + i128::from(interval) {
                return None;
            }
        }
        let first = u64::try_from(first).ok()?;
        if first < ready_ns || matches!(previous,Phase::Capped{tail,..} if first <= tail) {
            return None;
        }
        let batch = OutputBatch::new(first, interval, count)?;
        self.phase = Phase::Capped {
            hz,
            tail: batch.real_ns(),
        };
        if mode != CapMode::Target {
            self.cadence.used_cap();
        }
        Some(batch)
    }
}
