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
/// Delay another increase after rolling back a failed one.
const PATIENCE: u64 = 5_000_000_000;
const LONGEST: u64 = 80_000_000_000;
/// Windows in which a raise must show its gain. The game slows gradually.
const PROOF: u8 = 4;

/// After changing the game cap, discard the first measurement window.
/// Then either check a raise or resume ordinary measurement.
#[derive(Clone, Copy)]
enum Phase {
    Settle(Option<Raise>),
    Track(u8), // consecutive windows below target
    Probe,     // try a faster game cap for one window
    Check(Raise),
}

#[derive(Clone, Copy)]
struct Raise {
    from: usize,
    minimum_fps: f64,
    windows: u8,
    failed: bool,
}

pub struct Lowest {
    multiplier: usize,
    target: f64,
    previous: Option<Time>,
    intervals: [u64; WINDOW],
    count: usize,
    phase: Phase,
    since: Time,
    /// Back off when more generated frames only slow the game down.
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
            phase: Phase::Settle(None),
            since: Time::ZERO,
            refused: Time::ZERO,
            refusal: PATIENCE,
        }
    }
}

/// Pick the smallest divisor the measured game rate can sustain. None
/// means even 5× falls short, which matters when checking a raise.
fn required(mean: f64, target: f64, tolerance: u8) -> Option<usize> {
    let needed = mean * target / 1e9;
    (LEAST..=MOST).find(|&m| {
        let m = m as f64;
        needed <= m + m * f64::from(tolerance) / 1000.
    })
}

fn required_fps(rate: f64, from: usize, to: usize, target: f64, gain: u8) -> f64 {
    let possible = (rate * to as f64 / from as f64).min(target);
    if gain == 5 {
        (rate + possible) / 2.0
    } else {
        rate + (possible - rate) * f64::from(gain) / 10.0
    }
}

fn usual(intervals: &mut [u64; WINDOW], ignore: u8) -> f64 {
    intervals.sort_unstable();
    let usual = &intervals[..WINDOW - usize::from(ignore)];
    usual.iter().sum::<u64>() as f64 / usual.len() as f64
}

impl Lowest {
    pub fn get(&self) -> usize {
        self.multiplier
    }

    /// During a probe keep enough output capacity if the game stays slow.
    pub fn cap_multiplier(&self) -> usize {
        self.multiplier - usize::from(matches!(self.phase, Phase::Probe))
    }

    fn change(&mut self, now: Time, multiplier: usize, phase: Phase) {
        self.multiplier = multiplier;
        self.since = now;
        self.count = 0;
        self.phase = phase;
    }

    pub fn source(&mut self, now: Time, target: f64) -> usize {
        self.source_capped(now, target, 0)
    }

    pub fn source_capped(&mut self, now: Time, target: f64, user: u32) -> usize {
        self.tuned(now, target, user, &Rules::DEFAULT)
    }

    pub(crate) fn tuned(&mut self, now: Time, target: f64, user: u32, rules: &Rules) -> usize {
        let minimum = whole_divisor(target, user).unwrap_or(MOST).max(LEAST);
        let manual = usize::from(rules[Rule::Multiplier]);
        if manual != 0 {
            self.target = target;
            self.change(now, (manual + 1).max(minimum), Phase::Settle(None));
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
            self.refused = Time::ZERO;
            self.refusal = PATIENCE;
            self.change(now, next.max(minimum), Phase::Settle(None));
        }

        let elapsed = self.previous.replace(now).map(|old| now.since(old));
        let sample = elapsed.filter(|gap| (1..=PAUSE).contains(gap));
        if matches!(self.phase, Phase::Probe) && (sample.is_none() || self.multiplier <= minimum) {
            self.phase = Phase::Track(0);
        }
        let Some(gap) = sample else {
            self.count = 0;
            return self.multiplier;
        };
        self.intervals[self.count] = gap;
        self.count += 1;
        if self.count == WINDOW {
            self.count = 0;
            self.decide(now, minimum, rules);
        }
        self.multiplier
    }

    fn decide(&mut self, now: Time, minimum: usize, rules: &Rules) {
        let mean = usual(&mut self.intervals, rules[Rule::Ignore]);
        let wanted = required(mean, self.target, rules[Rule::Tolerance]);
        let m = self.multiplier;
        let short = wanted.is_none_or(|n| n > m);
        let rate = || m as f64 * 1e9 / mean;

        let previous = match self.phase {
            Phase::Track(n) => n,
            Phase::Probe => {
                self.since = now;
                if wanted.is_some_and(|n| n < m) {
                    // The faster cap is already in force. No settling window.
                    let next = m - 1;
                    self.change(
                        now,
                        next,
                        if next > minimum {
                            Phase::Probe
                        } else {
                            Phase::Track(0)
                        },
                    );
                    return;
                }
                0
            }
            Phase::Check(mut raise) => {
                let fails = short && rate() < raise.minimum_fps;
                if fails && raise.failed {
                    self.refused = now + self.refusal;
                    self.refusal = (2 * self.refusal).min(LONGEST);
                    self.change(now, raise.from.max(minimum), Phase::Settle(None));
                    return;
                }
                if raise.windows > 1 || fails {
                    raise.windows = (raise.windows - 1).max(1);
                    raise.failed = fails;
                    self.phase = Phase::Check(raise);
                    return;
                }
                self.refusal = PATIENCE;
                0
            }
            Phase::Settle(raise) => {
                self.phase = raise.map_or(Phase::Track(0), Phase::Check);
                return;
            }
        };

        if short {
            let streak = previous.saturating_add(1);
            if streak >= rules[Rule::Raise] && m < MOST && now >= self.refused {
                let next = wanted.unwrap_or(MOST);
                let raise = Raise {
                    from: m,
                    minimum_fps: required_fps(rate(), m, next, self.target, rules[Rule::Gain]),
                    windows: PROOF,
                    failed: false,
                };
                self.change(now, next, Phase::Settle(Some(raise)));
            } else {
                self.phase = Phase::Track(streak);
            }
        } else {
            let retry = u64::from(rules[Rule::Probe]) * 1_000_000_000;
            self.phase = if m > minimum && retry != 0 && now.since(self.since) >= retry {
                Phase::Probe
            } else {
                Phase::Track(0)
            };
        }
    }
}

#[cfg(kani)]
mod proofs;
