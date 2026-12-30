// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! The lowest fixed multiplier that reaches a target rate.
//!
//! The multiplier and a source cap make the target together, so every real
//! frame is shown. A cap hides how fast the game could run. The only way to
//! learn that a lower multiplier would do is to try it.
//!
//! A game that waits for the very frame it presented slows down with every
//! output in between. A higher multiplier then costs game frames and adds few
//! outputs, so a raise has to prove itself.
use crate::Time;

const LEAST: usize = 2;
/// Outputs per source that the models can make.
pub const MOST: usize = 5;
const WINDOW: usize = 16;
/// Outputs that a source may need beyond the multiplier. Until the next
/// multiplier is due, some sources get one more.
const MORE: f64 = 3.0 / WINDOW as f64;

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
/// Windows in a row that must fall short. A hitch must not cap the game lower
/// for seconds.
const SHORT: u8 = 5;
/// The slowest intervals of a window say more about loading than about speed.
const HITCHES: usize = 2;
/// Longer gaps are pauses.
const PAUSE: u64 = 250_000_000;
/// Test the next faster cap for one window without changing the output plan.
const CHECK: u64 = 3_000_000_000;
const PATIENCE: u64 = 5_000_000_000;
const LONGEST: u64 = 80_000_000_000;
/// Windows in which a raise must show its gain. The game slows gradually.
const PROOF: u8 = 4;

/// A multiplier that has not yet proved better than the one before.
struct Raise {
    from: usize,
    /// Outputs per second before it.
    rate: f64,
    windows: u8,
    /// The last window fell short. One may still be on its way.
    failed: bool,
}

pub struct Lowest {
    multiplier: usize,
    target: f64,
    previous: Option<Time>,
    intervals: [u64; WINDOW],
    count: usize,
    /// The window still holds sources from before a change.
    settling: bool,
    /// When the current multiplier began.
    since: Time,
    probing: bool,
    raise: Option<Raise>,
    /// Windows in a row that fell short.
    short: u8,
    /// No raise before this time. The next refusal lasts twice as long.
    refused: Time,
    refusal: u64,
}

impl Default for Lowest {
    fn default() -> Self {
        Self {
            multiplier: LEAST,
            target: 0.0,
            previous: None,
            intervals: [0; WINDOW],
            count: 0,
            settling: true,
            since: Time::ZERO,
            probing: false,
            raise: None,
            short: 0,
            refused: Time::ZERO,
            refusal: PATIENCE,
        }
    }
}

/// The outputs that one source has to bring at the rate of this window, and
/// the output rate.
fn measured(mean: f64, target: f64, multiplier: usize) -> (f64, f64) {
    (mean * target / 1e9, multiplier as f64 * 1e9 / mean)
}

impl Raise {
    /// It should bring at least half of what the outputs alone would add.
    fn disappoints(&self, multiplier: usize, target: f64, rate: f64) -> bool {
        let promised = self.rate * multiplier as f64 / self.from as f64;
        rate < (self.rate + promised.min(target)) / 2.0
    }
}

/// The mean without the slowest.
fn usual(intervals: &mut [u64; WINDOW]) -> f64 {
    intervals.sort_unstable();
    let usual = &intervals[..WINDOW - HITCHES];
    usual.iter().sum::<u64>() as f64 / usual.len() as f64
}

impl Lowest {
    pub fn get(&self) -> usize {
        self.multiplier
    }

    /// Only relax the source cap. The current plan can still supply all
    /// outputs if the source cannot take advantage of the extra time.
    pub fn cap_multiplier(&self) -> usize {
        self.multiplier - usize::from(self.probing)
    }

    fn change(&mut self, now: Time, multiplier: usize) {
        self.multiplier = multiplier;
        self.since = now;
        self.count = 0;
        self.settling = true;
        self.probing = false;
        self.short = 0;
    }

    /// Call once per source while a fixed multiplier serves the target.
    pub fn source(&mut self, now: Time, target: f64) -> usize {
        self.source_capped(now, target, 0)
    }

    pub fn source_capped(&mut self, now: Time, target: f64, user: u32) -> usize {
        self.source_with_spacing(now, target, user, false)
    }

    pub fn source_with_spacing(
        &mut self,
        now: Time,
        target: f64,
        user: u32,
        steady: bool,
    ) -> usize {
        let minimum = if steady {
            whole_divisor(target, user).unwrap_or(MOST).max(LEAST)
        } else {
            LEAST
        };
        // The whole-output clock already follows a cap within one percent.
        // Outside that band, favor a larger multiplier in steady mode.
        let budget = |m: usize| m as f64 + if steady { m as f64 / 100. } else { MORE };
        let viable =
            |m: usize| m > minimum && (user == 0 || target <= f64::from(user) * budget(m - 1));
        // A manual limit may rule out the lower multiplier on its own.
        // Respect changes to that limit during a trial as well.
        if self.probing && !viable(self.multiplier) {
            self.probing = false;
        }
        if self.target != target || self.multiplier < minimum {
            // A lower target can keep the old source rate with fewer outputs.
            let mut next = self.multiplier;
            while target < self.target
                && next > LEAST
                && target * self.multiplier as f64 <= self.target * (next - 1) as f64
            {
                next -= 1;
            }
            self.target = target;
            self.raise = None;
            self.refused = Time::ZERO;
            self.refusal = PATIENCE;
            self.change(now, next.max(minimum));
        }
        let elapsed = self.previous.replace(now).map(|old| now.since(old));
        let Some(elapsed) = elapsed.filter(|gap| (1..=PAUSE).contains(gap)) else {
            self.count = 0;
            self.probing = false;
            return self.multiplier;
        };
        self.intervals[self.count] = elapsed;
        self.count += 1;
        if self.count < WINDOW {
            return self.multiplier;
        }
        self.count = 0;
        if core::mem::take(&mut self.settling) {
            return self.multiplier;
        }
        let mean = usual(&mut self.intervals);
        let (needed, rate) = measured(mean, target, self.multiplier);
        if core::mem::take(&mut self.probing) {
            self.since = now;
            if needed <= budget(self.multiplier - 1) {
                self.change(now, self.multiplier - 1);
                // Continue down as soon as the faster source proves itself.
                self.probing = self.multiplier > LEAST && viable(self.multiplier);
                self.settling = false;
                return self.multiplier;
            }
        }
        let short = needed > budget(self.multiplier);
        if let Some(raise) = &mut self.raise {
            let fails = short && raise.disappoints(self.multiplier, target, rate);
            if fails && raise.failed {
                let from = raise.from;
                self.raise = None;
                self.refused = now + self.refusal;
                self.refusal = (2 * self.refusal).min(LONGEST);
                self.change(now, from.max(minimum));
                return self.multiplier;
            }
            raise.failed = fails;
            raise.windows -= 1;
            if raise.windows > 0 || fails {
                raise.windows = raise.windows.max(1);
                return self.multiplier;
            }
            self.raise = None;
            self.refusal = PATIENCE;
        }
        self.short = if short {
            self.short.saturating_add(1)
        } else {
            0
        };
        if short {
            if self.short >= SHORT && self.multiplier < MOST && now >= self.refused {
                let next = (self.multiplier + 1..MOST).find(|&m| needed <= budget(m));
                self.raise = Some(Raise {
                    from: self.multiplier,
                    rate,
                    windows: PROOF,
                    failed: false,
                });
                self.change(now, next.unwrap_or(MOST));
            }
        } else if self.multiplier > LEAST
            && now.since(self.since) >= CHECK
            && viable(self.multiplier)
        {
            self.probing = true;
        }
        self.multiplier
    }
}

#[cfg(kani)]
mod proofs;
