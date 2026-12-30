// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! How far apart frames usually are, from the times at which they finish.
use crate::{
    tuning::{Rule, Rules, Tuning},
    Time,
};

/// The gaps that count.
pub(crate) const MEMORY: usize = crate::tuning::Tuning::MAX_SAMPLES as usize;

/// Select the newest entries, independently of the size of the ring.
#[derive(Clone, Copy)]
pub(crate) struct History(u8, u8);

impl Default for History {
    fn default() -> Self {
        Self::new(Tuning::DEFAULT.cadence_history)
    }
}

impl History {
    pub(crate) fn new(samples: u8) -> Self {
        Self(samples.min(MEMORY as u8), Rules::DEFAULT[Rule::HitchFilter])
    }

    pub(crate) fn filtered(mut self, rules: Rules) -> Self {
        self.1 = rules[Rule::HitchFilter];
        self
    }

    pub(crate) fn estimate(self, ring: &[u64; MEMORY], count: usize) -> Option<u64> {
        let len = count.min(usize::from(self.0));
        match len {
            0 => None,
            1 => Some(ring[(count - 1) % MEMORY]),
            // Only copy and sort the requested samples. Keep the usual
            // four-frame path independent of the maximum window capacity.
            2..=4 => Some(self.recent(ring, count, &mut [0; 4])),
            _ => Some(self.recent(ring, count, &mut [0; MEMORY])),
        }
    }

    fn recent(self, ring: &[u64; MEMORY], count: usize, scratch: &mut [u64]) -> u64 {
        let len = count.min(usize::from(self.0));
        let samples = &mut scratch[..len];
        let first = (count - len) % MEMORY;
        let split = len.min(MEMORY - first);
        samples[..split].copy_from_slice(&ring[first..first + split]);
        samples[split..].copy_from_slice(&ring[..len - split]);
        usual(samples, self.1)
    }
}

/// A longer gap is a pause.
const PAUSE: u64 = 250_000_000;

#[derive(Default)]
pub struct Steady {
    rules: Rules,
    history: History,
    at: Option<Time>,
    /// Whether `at` dates the first generated image of its batch.
    first: bool,
    /// Two sources back, only when the last two timestamps differed in kind.
    alternate: Option<Time>,
    /// Device time has a different origin from all host observations.
    tick: Option<u64>,
    /// Start and length of a run without a measured first-image gap.
    unmeasured: Option<(Time, usize)>,
    /// The latest ones, in no order.
    gaps: [u64; MEMORY],
    /// How many there have been since the last pause.
    count: usize,
}

impl Steady {
    pub fn configured(tuning: Tuning) -> Self {
        Self {
            rules: tuning.rules,
            history: History::new(tuning.cadence_history).filtered(tuning.rules),
            ..Self::default()
        }
    }

    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    pub fn with_history(samples: u8) -> Self {
        Self {
            history: History::new(samples),
            ..Self::default()
        }
    }

    /// Restart observations while retaining the profile's history length.
    pub fn reset(&mut self) {
        *self = Self {
            rules: self.rules,
            history: self.history,
            ..Self::default()
        };
    }

    /// Report when the whole batch finished.
    pub fn finished(&mut self, at: Time) {
        self.observe(at, false);
    }

    /// Report when the first generated image was ready.
    pub fn first_finished(&mut self, at: Time) {
        self.observe(at, true);
    }

    /// Prefer consecutive device timestamps. Keep the matching worker
    /// observation so a missing query can still form a host-only pair.
    pub fn first_tick(&mut self, tick: u64, period: f32, seen: Option<Time>) {
        if let Some(at) = seen.filter(|_| self.tick.is_none() && self.first && self.at.is_some()) {
            self.first_finished(at);
            self.tick = Some(tick);
            return;
        }
        let previous = self.tick;
        self.interrupt();
        self.first = true;
        self.at = seen;
        self.tick = Some(tick);
        if let Some(previous) = previous {
            let gap = (tick.wrapping_sub(previous) as f64 * f64::from(period) + 0.5) as u64;
            if (1..=PAUSE).contains(&gap) {
                self.gaps[self.count % MEMORY] = gap;
                self.count += 1;
            } else {
                self.count = 0;
            }
        }
    }

    /// An already finished first image may still have a watched batch end.
    /// After the configured run of unmeasured intervals, faster source
    /// arrivals can disprove a stale period. Never slow down to match a queue.
    pub fn observe_first(
        &mut self,
        outputs: usize,
        arrival: Time,
        first: Option<Time>,
        end: Option<Time>,
    ) {
        let before = self.count;
        let unmeasured = self.unmeasured;
        match (first, end) {
            (Some(at), _) => self.first_finished(at),
            // An isolated missed first image need not switch clocks. Start
            // using watched ends once the previous first was also unknown.
            (_, Some(at)) if self.at.is_none() || !self.first => self.finished(at),
            _ => self.interrupt(),
        }
        // This is independent of the window used to smooth measured intervals.
        let fallback = usize::from(self.rules[Rule::Fallback]);
        if self.count != before || fallback == 0 {
            return;
        }
        let Some((start, gaps)) = unmeasured else {
            self.unmeasured = Some((arrival, 0));
            return;
        };
        if gaps + 1 < fallback {
            self.unmeasured = Some((start, gaps + 1));
            return;
        }
        let period = arrival.since(start) / fallback as u64;
        if (outputs as u64 * 1_000_000..=PAUSE).contains(&period)
            && self.usual().is_none_or(|old| period < old)
        {
            self.gaps[0] = period;
            self.count = 1;
        }
        self.unmeasured = Some((arrival, 0));
    }

    fn observe(&mut self, at: Time, first: bool) {
        self.tick = None;
        self.unmeasured = None;
        let switched = self.first != first;
        self.first = first;
        let Some(before) = self.at.replace(at) else {
            return;
        };
        let gap = at.since(before);
        if !(1..=PAUSE).contains(&gap) {
            self.count = 0;
            self.alternate = None;
            return;
        }
        // A first image and a batch end cannot form a gap. If they
        // alternate, the image two sources back is of the same kind.
        let earlier = self.alternate.take();
        let gap = if switched {
            self.alternate = Some(before);
            let Some(earlier) = earlier else { return };
            at.since(earlier) / 2
        } else {
            gap
        };
        if (1..=PAUSE).contains(&gap) {
            self.gaps[self.count % MEMORY] = gap;
            self.count += 1;
        }
    }

    pub fn usual(&self) -> Option<u64> {
        self.history.estimate(&self.gaps, self.count)
    }

    /// The step between outputs that share the usual gap evenly, or `least` if
    /// that is longer.
    pub fn step(&self, least: u64, outputs: usize) -> Option<u64> {
        let step = self.usual().unwrap_or(0).max(least) / outputs as u64;
        (1_000_000..=1_000_000_000).contains(&step).then_some(step)
    }

    /// The next frame does not follow the last one.
    pub fn interrupt(&mut self) {
        self.tick = None;
        self.at = None;
        self.alternate = None;
        self.unmeasured = None;
    }
}

/// The mean without hitches. A zero threshold includes every sample.
fn usual(gaps: &mut [u64], factor: u8) -> u64 {
    let count = gaps.len();
    gaps.sort_unstable();
    let twice_median = gaps[(count - 1) / 2] + gaps[count / 2];
    let limit = if factor == 0 {
        u64::MAX
    } else {
        twice_median * u64::from(factor) / 2
    };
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
    /// The first image can leave while later images are being generated.
    /// Give their copies some of the time we would have made up, shared
    /// evenly across all gaps. A queued batch still drains at
    /// full speed and a late one still starts immediately.
    pub fn from_first(ready: u64, interval: u64, outputs: usize) -> Self {
        Self::tuned(ready, interval, outputs, true, &Rules::DEFAULT)
    }

    pub fn tuned(
        ready: u64,
        interval: u64,
        outputs: usize,
        per_image: bool,
        rules: &Rules,
    ) -> Self {
        let mut spread = Self::base(ready, interval, outputs, rules);
        if !per_image {
            return spread;
        }
        let extra = scale(
            patience(interval - spread.step, ready, interval),
            rules[Rule::PerImage],
        );
        spread.first += extra;
        spread.step += extra;
        spread
    }

    /// For a batch that finished `ready` after the last output, with its
    /// outputs usually `interval` apart. It keeps a quarter of that distance.
    pub fn new(ready: u64, interval: u64, outputs: usize) -> Self {
        Self::base(ready, interval, outputs, &Rules::DEFAULT)
    }

    fn base(ready: u64, interval: u64, outputs: usize, rules: &Rules) -> Self {
        let start = ready.max(interval / 4);
        let shortfall = interval.saturating_sub(start);
        let (closer, wait) = (
            shortfall / outputs as u64,
            scale(
                patience(shortfall, ready, interval) / outputs as u64,
                rules[Rule::Smooth],
            ),
        );
        Self {
            first: start + closer * (outputs as u64 - 1) + wait,
            step: interval - closer + wait,
            early: closer > 0,
        }
    }
}

fn scale(wait: u64, tenths: u8) -> u64 {
    if tenths == 10 {
        wait
    } else {
        (u128::from(wait) * u128::from(tenths) / 10) as u64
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
        assert_eq!(steady.usual(), None);
        steady.finished(at(34));
        assert_eq!(steady.usual(), Some(16 * MS));
        steady.finished(at(50));
        assert_eq!(steady.usual(), Some(16 * MS));
        steady.interrupt();
        steady.first_finished(at(80));
        steady.interrupt();
        steady.first_finished(at(112));
        assert_eq!(steady.usual(), Some(16 * MS));
        steady.first_finished(at(132));
        assert_eq!(steady.usual(), Some(52 * MS / 3));
    }

    #[test]
    fn alternating_first_and_last_use_matching_pairs_only() {
        let mut s = Steady::default();
        for i in 0..100 {
            if i % 2 == 0 {
                s.first_finished(at(i * 16));
            } else {
                s.finished(at(i * 16 + 2));
            }
            if i >= 2 {
                assert_eq!(s.step(0, 4), Some(4 * MS));
            }
        }
        s.first_finished(at(2000));
        assert_eq!(s.usual(), None);
        s.finished(at(2018));
        s.interrupt();
        s.first_finished(at(2048));
        assert_eq!(s.usual(), None);
    }

    #[test]
    fn arrival_fallback_requires_a_millisecond_per_output() {
        for outputs in 3..=5 {
            for gap in [outputs as u64 - 1, outputs as u64] {
                let mut s = Steady::default();
                for i in 0..=4 {
                    s.observe_first(outputs, at(gap * i as u64), None, None);
                }
                assert_eq!(s.usual(), (gap == outputs as u64).then_some(gap * MS));
            }
        }
    }

    #[test]
    fn one_missed_first_keeps_the_estimate_but_a_queue_uses_watched_ends() {
        let mut s = Steady::default();
        for i in [0, 16, 32] {
            s.observe_first(4, at(i), Some(at(i + 2)), None);
        }
        s.observe_first(4, at(48), None, Some(at(54)));
        s.observe_first(4, at(68), Some(at(70)), None);
        assert_eq!(s.usual(), Some(16 * MS));
        for i in [76, 84, 92, 100, 108, 116] {
            s.observe_first(4, at(i), None, Some(at(i + 5)));
        }
        assert_eq!(s.usual(), Some(8 * MS));
    }

    #[test]
    fn a_backlog_can_shorten_but_never_lengthen_the_period() {
        let mut s = Steady::default();
        for i in 0..5 {
            s.first_finished(at(i * 32));
        }
        for i in 0..4 {
            s.observe_first(4, at(136 + i * 8), None, None);
            assert_eq!(s.usual(), Some(32 * MS));
        }
        s.observe_first(4, at(168), None, None);
        assert_eq!(s.step(0, 4), Some(2 * MS));
        assert_eq!(s.step(16 * MS, 4), Some(4 * MS));
        for i in 1..=8 {
            s.observe_first(4, at(168 + i * 32), None, None);
        }
        assert_eq!(s.usual(), Some(8 * MS));
        s.observe_first(4, at(456), None, Some(at(460)));
        s.observe_first(4, at(488), None, Some(at(476)));
        assert_eq!(s.usual(), Some(12 * MS));
    }
}
