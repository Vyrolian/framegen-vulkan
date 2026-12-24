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
const MORE: f64 = 0.1;
/// Windows in a row that must fall short. A hitch must not cap the game lower
/// for seconds.
const SHORT: u8 = 5;
/// The slowest intervals of a window say more about loading than about speed.
const HITCHES: usize = 2;
/// Longer gaps are pauses.
const PAUSE: u64 = 250_000_000;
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
    patience: u64,
    trying: bool,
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
            patience: PATIENCE,
            trying: false,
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

    fn change(&mut self, now: Time, multiplier: usize) {
        self.multiplier = multiplier;
        self.since = now;
        self.count = 0;
        self.settling = true;
        self.short = 0;
    }

    /// Call once per source while a fixed multiplier serves the target.
    pub fn source(&mut self, now: Time, target: f64) -> usize {
        if self.target != target {
            self.target = target;
            self.patience = PATIENCE;
            self.trying = false;
            self.raise = None;
            self.refused = Time::ZERO;
            self.refusal = PATIENCE;
            self.change(now, self.multiplier);
        }
        let elapsed = self.previous.replace(now).map(|old| now.since(old));
        let Some(elapsed) = elapsed.filter(|gap| (1..=PAUSE).contains(gap)) else {
            self.count = 0;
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
        let short = needed > self.multiplier as f64 + MORE;
        if let Some(raise) = &mut self.raise {
            let fails = short && raise.disappoints(self.multiplier, target, rate);
            if fails && raise.failed {
                let from = raise.from;
                self.raise = None;
                self.refused = now + self.refusal;
                self.refusal = (2 * self.refusal).min(LONGEST);
                self.change(now, from);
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
            // A try that fails ends at once.
            let proved = self.trying || self.short >= SHORT;
            if proved && self.multiplier < MOST && now >= self.refused {
                if core::mem::take(&mut self.trying) {
                    self.patience = (2 * self.patience).min(LONGEST);
                }
                let next = (self.multiplier + 1..MOST).find(|&m| needed <= m as f64 + MORE);
                self.raise = Some(Raise {
                    from: self.multiplier,
                    rate,
                    windows: PROOF,
                    failed: false,
                });
                self.change(now, next.unwrap_or(MOST));
            }
        } else {
            if core::mem::take(&mut self.trying) {
                self.patience = PATIENCE;
            }
            if self.multiplier > LEAST && now.since(self.since) >= self.patience {
                self.change(now, self.multiplier - 1);
                self.trying = true;
            }
        }
        self.multiplier
    }
}

#[cfg(kani)]
mod proofs;
