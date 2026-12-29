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
    /// Whether `at` dates the first generated image of its batch.
    first: bool,
    /// The latest ones, in no order.
    gaps: [u64; MEMORY],
    /// How many there have been since the last pause.
    count: usize,
}

impl Steady {
    /// Report when the whole batch finished.
    pub fn finished(&mut self, at: Time) {
        self.observe(at, false);
    }

    /// Report when the first generated image was ready.
    pub fn first_finished(&mut self, at: Time) {
        self.observe(at, true);
    }

    fn observe(&mut self, at: Time, first: bool) {
        // A switch would add or subtract the time to generate the remaining
        // images. Keep the known gaps and start a new pair at this sample.
        if self.first != first {
            self.first = first;
            self.interrupt();
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn at(ms: u64) -> Time {
        Time::from_ns(ms * MS)
    }

    #[test]
    fn a_single_fallback_keeps_the_four_way_step() {
        let mut steady = Steady::default();
        for ms in [0, 16, 32, 48, 64] {
            steady.first_finished(at(ms));
        }
        // The fallback at 80 ms takes two more milliseconds to finish.
        steady.finished(at(82));
        assert_eq!(steady.step(0, 4), Some(4 * MS));
        steady.first_finished(at(96));
        assert_eq!(steady.step(0, 4), Some(4 * MS));
        steady.first_finished(at(116));
        assert_eq!(steady.usual(), Some(17 * MS));
    }

    #[test]
    fn switches_and_interruptions_start_fresh_pairs() {
        let mut steady = Steady::default();
        steady.finished(at(2));
        steady.first_finished(at(16));
        steady.finished(at(34));
        assert_eq!(steady.usual(), None);
        steady.finished(at(50));
        assert_eq!(steady.usual(), Some(16 * MS));
        steady.interrupt();
        steady.first_finished(at(80));
        steady.interrupt();
        steady.first_finished(at(112));
        assert_eq!(steady.usual(), Some(16 * MS));
        steady.first_finished(at(132));
        assert_eq!(steady.usual(), Some(18 * MS));
    }
}
