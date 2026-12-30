// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The lowest fixed multiplier that reaches a target rate.
//!
//! A cap hides how fast a game could run. Only count spare time seen on
//! both the game and GPU sides. Never lift the cap just to measure it.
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

    fn set(&mut self, multiplier: usize) {
        self.multiplier = multiplier;
        self.window = Window::default();
        self.settling = true;
        self.consecutive = 0;
        self.change = None;
        self.rejected = None;
    }

    pub fn source(&mut self, now: Time, target: f64) -> usize {
        self.source_capped(now, target, 0)
    }

    pub fn source_capped(&mut self, now: Time, target: f64, user: u32) -> usize {
        self.measured(now, target, user, 0, &Rules::DEFAULT)
    }

    /// Spare time must come from the interval ending at this admission.
    pub fn measured(
        &mut self,
        now: Time,
        target: f64,
        user: u32,
        spare_ns: u64,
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
                self.change = None;
            }
            return self.multiplier;
        }
        self.window.work += gap.saturating_sub(spare_ns);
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
        if self.consecutive < rules[Rule::Confirm] {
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
