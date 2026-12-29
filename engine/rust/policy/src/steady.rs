// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! How far apart frames usually are, from the times at which they finish.
use crate::Time;

/// The gaps that count.
pub(crate) const MEMORY: usize = 4;
/// A longer gap is a pause.
const PAUSE: u64 = 250_000_000;

#[derive(Default)]
pub struct Steady {
    at: Option<Time>,
    /// The latest ones, in no order.
    gaps: [u64; MEMORY],
    /// How many there have been since the last pause.
    count: usize,
}

impl Steady {
    /// Report when a frame finished.
    pub fn finished(&mut self, at: Time) {
        let Some(before) = self.at.replace(at) else {
            return;
        };
        let gap = at.since(before);
        if (1..=PAUSE).contains(&gap) {
            self.gaps[self.count % MEMORY] = gap;
            self.count += 1;
        } else {
            self.count = 0;
        }
    }

    pub fn usual(&self) -> Option<u64> {
        (self.count > 0).then(|| usual(self.gaps, self.count.min(MEMORY)))
    }

    /// The step between outputs that share the usual gap evenly, or `least` if
    /// that is longer.
    pub fn step(&self, least: u64, outputs: usize) -> Option<u64> {
        let step = self.usual().unwrap_or(0).max(least) / outputs as u64;
        (1_000_000..=1_000_000_000).contains(&step).then_some(step)
    }

    /// The next frame does not follow the last one.
    pub fn interrupt(&mut self) {
        self.at = None;
    }
}

/// The mean without hitches, which are more than twice the median.
pub(crate) fn usual(mut gaps: [u64; MEMORY], count: usize) -> u64 {
    let gaps = &mut gaps[..count];
    gaps.sort_unstable();
    let limit = gaps[(count - 1) / 2] + gaps[count / 2];
    let (sum, count) = gaps
        .iter()
        .take_while(|&&gap| gap <= limit)
        .fold((0, 0), |(sum, n), gap| (sum + gap, n + 1));
    sum / count
}

/// Output times of a batch that is not placed inside a cap, in nanoseconds
/// after the last output.
pub struct Spread {
    pub first: u64,
    /// From one output to the next. The last one is the real frame.
    pub step: u64,
    /// The batch finished before its first output was due, so its outputs share
    /// the time since the last one evenly.
    pub early: bool,
}

impl Spread {
    /// A direct first image can leave while the next two are still being
    /// generated. Give their copies some of the time we would have made up,
    /// shared evenly across all four gaps. A queued batch still drains at
    /// full speed and a late one still starts immediately.
    pub fn from_first(ready: u64, interval: u64) -> Self {
        let mut spread = Self::new(ready, interval, 4);
        let extra = patience(interval - spread.step, ready, interval);
        spread.first += extra;
        spread.step += extra;
        spread
    }

    /// For a batch that finished `ready` after the last output, with its
    /// outputs usually `interval` apart. It keeps a quarter of that distance.
    pub fn new(ready: u64, interval: u64, outputs: usize) -> Self {
        let start = ready.max(interval / 4);
        let shortfall = interval.saturating_sub(start);
        let (closer, wait) = (
            shortfall / outputs as u64,
            patience(shortfall, ready, interval) / outputs as u64,
        );
        Self {
            first: start + closer * (outputs as u64 - 1) + wait,
            step: interval - closer + wait,
            early: closer > 0,
        }
    }
}

/// How long the real frame of an early batch waits. The more of its interval
/// is over, the more of the rest, so that small jitter does not show. A batch
/// from a queue comes right after the last output and does not wait.
fn patience(rest: u64, over: u64, interval: u64) -> u64 {
    let wait = u128::from(rest) * u128::from(over) / u128::from(interval);
    wait.min(rest.into()) as u64
}

#[cfg(kani)]
mod proofs;
