// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The lowest fixed multiplier that reaches a target rate.
//!
//! A cap hides how fast a game could run. Only count spare time seen on
//! both the game and GPU sides. If those observations disappear, fall
//! back to counting output slots from arrivals instead of testing caps.
use crate::{
    tuning::{Rule, Rules},
    Time,
};

const LEAST: usize = 2;
/// Outputs per source that the models can make.
pub const MOST: usize = 5;
const WINDOW: usize = 16;

/// Smallest whole divisor that respects a manual source limit. Two reports
/// of the same refresh can differ by a nanosecond. Do not select an extra
/// multiplier because a 144 Hz mode was reported as 144.000009 Hz.
pub fn whole_divisor(target: f64, user: u32) -> Option<usize> {
    if user == 0 {
        return Some(1);
    }
    let per_step = f64::from(user) * (1.0 + target / 1e9);
    (1..=MOST).find(|&m| target <= per_step * m as f64)
}

/// Longer gaps are pauses.
const PAUSE: u64 = 250_000_000;
/// Measured work over consecutive sources. Comparing complete intervals
/// keeps a long frame and its short neighbour together.
#[derive(Clone, Copy, Default)]
struct Window {
    count: usize,
    work: u64,
    measured: usize,
    measured_work: u64,
    /// Only a whole group with removable time on every frame can
    /// demonstrate a faster cap without averaging over more groups.
    peak_work: u64,
    without_spare: bool,
}

#[derive(Clone, Copy)]
struct Change {
    from: usize,
    /// How far behind the target this source was, in output intervals.
    deficit: f64,
}

pub struct Lowest {
    multiplier: usize,
    target: f64,
    previous: Option<Time>,
    window: Window,
    /// With no usable telemetry, keep only the minimum divisor and let
    /// the grid fill the time between actual arrivals.
    variable: bool,
    missing: u8,
    settling: bool,
    candidate: usize,
    consecutive: u8,
    change: Option<Change>,
    /// A synchronous game can consume every additional slot waiting for
    /// its own output. Remember that result until the load changes.
    rejected: Option<usize>,
}

impl Default for Lowest {
    fn default() -> Self {
        Self {
            multiplier: LEAST,
            target: 0.0,
            previous: None,
            window: Window::default(),
            variable: false,
            missing: 0,
            settling: true,
            candidate: LEAST,
            consecutive: 0,
            change: None,
            rejected: None,
        }
    }
}

fn required(load: f64, current: usize, tolerance: u8) -> usize {
    (LEAST..MOST)
        .find(|&m| {
            let margin = f64::from(tolerance) / 1000.;
            load <= m as f64
                * if m < current {
                    1.0 - margin
                } else {
                    1.0 + margin
                }
        })
        .unwrap_or(MOST)
}

impl Lowest {
    pub fn get(&self) -> usize {
        self.multiplier
    }

    pub(crate) fn variable(&self) -> bool {
        self.variable
    }

    fn set(&mut self, multiplier: usize) {
        self.multiplier = multiplier;
        self.window = Window::default();
        self.variable = false;
        self.missing = 0;
        self.settling = true;
        self.consecutive = 0;
        self.change = None;
        self.rejected = None;
    }

    pub fn source(&mut self, now: Time, target: f64) -> usize {
        self.source_capped(now, target, 0)
    }

    pub fn source_capped(&mut self, now: Time, target: f64, user: u32) -> usize {
        // The caller supplies the work interval directly, with no hold to remove.
        self.measured(now, target, user, Some(0), &Rules::DEFAULT)
    }

    /// None means no observation. Some(0) means the measurement was
    /// available and the whole interval was needed.
    pub fn measured(
        &mut self,
        now: Time,
        target: f64,
        user: u32,
        spare_ns: Option<u64>,
        rules: &Rules,
    ) -> usize {
        let minimum = whole_divisor(target, user).unwrap_or(MOST).max(LEAST);
        let manual = usize::from(rules[Rule::Multiplier]);
        if manual != 0 {
            self.target = target;
            self.set((manual + 1).max(minimum));
            self.previous = None;
            return self.multiplier;
        }

        if self.target != target || self.multiplier < minimum {
            // A lower target can keep the old source rate with fewer outputs.
            let mut next = self.multiplier;
            while target < self.target
                && next > minimum
                && target * self.multiplier as f64 <= self.target * (next - 1) as f64
            {
                next -= 1;
            }
            self.target = target;
            self.set(next.max(minimum));
        }

        let gap = self.previous.replace(now).map_or(0, |old| now.since(old));
        if !(1..=PAUSE).contains(&gap) {
            self.window = Window::default();
            // A bad timestamp invalidates the partial measurement only.
            // A real pause also breaks the run of complete measurements.
            if gap > PAUSE {
                self.consecutive = 0;
                self.missing = 0;
                self.change = None;
            }
            return self.multiplier;
        }
        let spare = spare_ns.unwrap_or(0);
        let work = gap.saturating_sub(spare);
        self.window.work += work;
        self.window.peak_work = self.window.peak_work.max(work);
        self.window.without_spare |= spare == 0;
        if spare_ns.is_some() {
            self.window.measured += 1;
            self.window.measured_work += work;
        }
        self.window.count += 1;
        if self.window.count == WINDOW {
            let window = core::mem::take(&mut self.window);
            if self.settling {
                self.settling = false;
            } else {
                self.decide(window, minimum, rules);
            }
        }
        self.multiplier
    }

    fn decide(&mut self, window: Window, minimum: usize, rules: &Rules) {
        let m = self.multiplier;
        let load = window.work as f64 * self.target / (1e9 * WINDOW as f64);
        let next = required(load, m, rules[Rule::Tolerance]).max(minimum);
        // Missing data cannot justify keeping a slow cap indefinitely.
        // Re-arm only after recovery at the faster rate, so a change of
        // cap that hides its own timing cannot cause repeated trials.
        if self.variable {
            if window.measured == 0 || next != minimum {
                self.consecutive = 0;
            } else {
                self.consecutive += 1;
                if self.consecutive >= rules[Rule::Confirm] {
                    self.set(minimum);
                }
            }
            return;
        }
        // Sparse samples can show room for a faster cap while charging
        // missing observations at full cost hides it. In that case let
        // arrivals decide, without guessing how much work was missed.
        let uncertain = m > minimum
            && window.measured < WINDOW
            && (window.measured == 0 || {
                let known =
                    window.measured_work as f64 * self.target / (1e9 * window.measured as f64);
                required(known, m, rules[Rule::Tolerance]) < m
            });
        if uncertain {
            self.missing += 1;
        } else {
            self.missing = 0;
        }
        let deficit = load - m as f64;
        let rollback = self.change.filter(|c| deficit >= c.deficit);
        let wanted = rollback.map_or(next, |c| c.from.max(minimum));
        // A drop from 5× can be clear even if only some windows fit 2×.
        // Take the smallest change sustained by every window.
        if self.consecutive == 0 || self.candidate.cmp(&m) != wanted.cmp(&m) {
            self.candidate = wanted;
            self.consecutive = 0;
        } else if wanted.abs_diff(m) < self.candidate.abs_diff(m) {
            self.candidate = wanted;
        }
        self.consecutive += 1;
        let confirmed = self.consecutive >= rules[Rule::Confirm];
        if self.missing >= rules[Rule::Confirm] {
            self.missing = 0;
            if !confirmed || self.candidate >= m {
                self.set(minimum);
                self.variable = true;
                return;
            }
        }
        if !confirmed {
            // Before the averages agree, only take a faster rate that
            // even the slowest measured frame in this group supports.
            if next < m && rollback.is_none() && !window.without_spare {
                let sustained = required(
                    window.peak_work as f64 * self.target / 1e9,
                    m,
                    rules[Rule::Tolerance],
                )
                .max(minimum);
                if sustained < m && self.rejected != Some(sustained) {
                    self.set(sustained);
                }
            }
            return;
        }
        self.consecutive = 0;
        self.change = None;
        let wanted = self.candidate.max(minimum);
        if self.rejected == Some(wanted) {
            return;
        }
        self.rejected = None;
        if wanted == m {
            return;
        }
        self.set(wanted);
        if rollback.is_some() {
            self.rejected = Some(m);
        } else if wanted > m {
            self.change = Some(Change { from: m, deficit });
        }
    }
}

#[cfg(kani)]
mod proofs;
