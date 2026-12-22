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
const LEAST: usize = 2;
/// Outputs per source that the models can make.
pub const MOST: usize = 5;
const WINDOW: usize = 16;
/// When the outputs count as too few.
#[derive(Clone, Copy)]
pub struct Demand {
    /// Outputs that a source at each multiplier may lack.
    slack: f64,
    more: f64,
    /// Windows in a row that must fall short.
    windows: u8,
}
impl Demand {
    fn most(&self, multiplier: usize) -> f64 {
        multiplier as f64 * self.slack + self.more
    }
}
/// A game that waits for its frames gets a higher multiplier early.
pub const STRICT: Demand = Demand {
    slack: 1.05,
    more: 0.0,
    windows: 1,
};
/// Any other game can get one more output for some sources. A cap for the next
/// multiplier has to cost almost no real frames, and a hitch must not set it.
pub const LOOSE: Demand = Demand {
    slack: 1.0,
    more: 0.8,
    windows: 5,
};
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
    previous: Option<u64>,
    intervals: [u64; WINDOW],
    count: usize,
    /// The window still holds sources from before a change.
    settling: bool,
    /// When the current multiplier began.
    since: u64,
    patience: u64,
    trying: bool,
    raise: Option<Raise>,
    /// Windows in a row that fell short.
    short: u8,
    /// No raise before this time. The next refusal lasts twice as long.
    refused: u64,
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
            since: 0,
            patience: PATIENCE,
            trying: false,
            raise: None,
            short: 0,
            refused: 0,
            refusal: PATIENCE,
        }
    }
}

impl Lowest {
    pub fn get(&self) -> usize {
        self.multiplier
    }

    fn change(&mut self, now: u64, multiplier: usize) {
        self.multiplier = multiplier;
        self.since = now;
        self.count = 0;
        self.settling = true;
        self.short = 0;
    }

    /// Call once per source while a fixed multiplier serves the target.
    pub fn source(&mut self, now: u64, target: f64, demand: Demand) -> usize {
        if self.target != target {
            self.target = target;
            self.patience = PATIENCE;
            self.trying = false;
            self.raise = None;
            self.refused = 0;
            self.refusal = PATIENCE;
            self.change(now, self.multiplier);
        }
        let elapsed = self
            .previous
            .replace(now)
            .map(|old| now.saturating_sub(old));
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
        self.intervals.sort_unstable();
        let usual = &self.intervals[..WINDOW - HITCHES];
        let mean = usual.iter().sum::<u64>() as f64 / usual.len() as f64;
        // Outputs that one source has to bring at the rate of this window.
        let needed = mean * target / 1e9;
        let rate = self.multiplier as f64 * 1e9 / mean;
        let short = needed > demand.most(self.multiplier);
        if let Some(raise) = &mut self.raise {
            // At least half of what the outputs alone would add.
            let promised = raise.rate * self.multiplier as f64 / raise.from as f64;
            let fails = short && rate < (raise.rate + promised.min(target)) / 2.0;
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
            let proved = self.trying || self.short >= demand.windows;
            if proved && self.multiplier < MOST && now >= self.refused {
                if core::mem::take(&mut self.trying) {
                    self.patience = (2 * self.patience).min(LONGEST);
                }
                let next = (self.multiplier + 1..MOST).find(|&m| needed <= demand.most(m));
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
            if self.multiplier > LEAST && now - self.since >= self.patience {
                self.change(now, self.multiplier - 1);
                self.trying = true;
            }
        }
        self.multiplier
    }
}
