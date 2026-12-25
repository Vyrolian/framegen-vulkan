// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! How far apart frames usually are, from the times at which they finish.
use crate::Time;

/// The gaps that count.
const MEMORY: usize = 4;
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
fn usual(mut gaps: [u64; MEMORY], count: usize) -> u64 {
    let gaps = &mut gaps[..count];
    gaps.sort_unstable();
    let limit = gaps[(count - 1) / 2] + gaps[count / 2];
    let (sum, count) = gaps
        .iter()
        .take_while(|&&gap| gap <= limit)
        .fold((0, 0), |(sum, n), gap| (sum + gap, n + 1));
    sum / count
}

#[cfg(kani)]
mod proofs;
