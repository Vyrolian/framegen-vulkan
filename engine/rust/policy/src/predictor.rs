// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Predicts when a game at the GPU's limit should start its next frame: so
//! late that its input is fresh, and early enough that the GPU does not run
//! dry. Absolute times and signed durations are nanoseconds.

const MS: i64 = 1_000_000;

/// How a source came to the GPU.
#[derive(Clone, Copy, Debug)]
pub struct Arrival {
    pub source: u64,
    /// The hand-over, without the time that the driver blocked the game. A
    /// driver with a full queue blocks a submission until the GPU gets
    /// further, so that time says that the frame was early, not late.
    pub ready: i64,
    /// The submission of its first work. Without that, the hand-over.
    pub first: i64,
    /// The latest submission of further work at which the GPU had already
    /// finished the work before it, or zero.
    pub dry: i64,
    /// When the game last went on after a wait before the hand-over, from the
    /// end that the prediction of that moment assumed. That can have been for
    /// a later source. None when it did not wait for one.
    pub after: Option<i64>,
    /// Since the source before, the game slept until a predicted release, so
    /// the prediction chose when it went on. How late its thread woke up does
    /// not matter.
    pub held: bool,
}

/// When the game should start a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prediction {
    /// The end of the batch before it, as far as anyone knows.
    pub end: i64,
    pub release: i64,
}

impl Arrival {
    /// Whether the GPU had nothing to do before or during this source, when
    /// the batch before it ended at `end`.
    fn starved(&self, end: i64) -> bool {
        self.first > end || self.dry > end
    }
}

/// Predicts the length of the next batch. A load that moves needs the latest
/// length, one that only jitters needs an average. This takes the one that
/// guessed better lately.
#[derive(Clone, Copy)]
struct Length {
    latest: i64,
    average: i64,
    /// How far each of them was off, on average.
    errors: [i64; 2],
}

impl Length {
    fn new(length: i64) -> Self {
        Self {
            latest: length,
            average: length,
            errors: [0; 2],
        }
    }

    fn guess(&self) -> i64 {
        let [latest, average] = self.errors;
        if latest < average {
            self.latest
        } else {
            self.average
        }
    }

    fn learn(&mut self, length: i64) {
        for (error, guess) in self.errors.iter_mut().zip([self.latest, self.average]) {
            *error += ((length - guess).abs() - *error) / 16;
        }
        self.latest = length;
        self.average += (length - self.average) / 16;
    }
}

pub struct Predictor {
    /// The length of a batch on a busy GPU.
    length: Length,
    /// From the end of the batch before a source to the release with which it
    /// would have arrived exactly then, on average. None before the first one.
    usual: Option<i64>,
    /// How much later than that to release. Negative: earlier.
    margin: i64,
    /// How far single sources are from the usual offset, on average.
    spread: i64,
    /// How many sources those two know, at most 16.
    known: i64,
    last: Option<(u64, i64)>,
    /// The latest sources.
    seen: [Option<Arrival>; 8],
    next: usize,
}

impl Predictor {
    const MAX_LAG: i64 = 4;
    /// One source in this many may find the GPU idle. An idle millisecond
    /// then counts as much as four milliseconds of delay.
    const SHARE: i64 = 5;
    /// The margin still moves when all sources arrive alike.
    const LEAST_SPREAD: i64 = 20_000;

    pub fn new(period_ns: i64) -> Self {
        Self {
            length: Length::new(period_ns),
            usual: None,
            margin: 0,
            spread: 0,
            known: 0,
            last: None,
            seen: [None; 8],
            next: 0,
        }
    }

    fn find(&self, source: u64) -> Option<Arrival> {
        self.seen
            .iter()
            .flatten()
            .copied()
            .find(|s| s.source == source)
    }

    /// The offsets stay within this. A game can wait for a present that is
    /// several frames older.
    fn longest(&self, frame: i64) -> i64 {
        3 * self.length.guess().max(frame)
    }

    /// The batch before this source ended at `end`.
    fn resolve(&mut self, end: i64, seen: Arrival, frame: i64) {
        let Some(after) = seen.after else {
            return;
        };
        let longest = self.longest(frame);
        let bound = |v: i64| v.clamp(-longest, longest);
        // The offset that would have been right for this source: the one that
        // the game really went on with, and what was left at its arrival. If
        // that one was for a source L later, the average answers to its own
        // changes L sources late. A 16th is stable for that up to L = 24.
        let right = bound(bound(after) + bound(end - seen.ready));
        let usual = self.usual.unwrap_or(right);
        // Settles where one source in SHARE finds the GPU idle. The step must
        // not depend on this source, or the share would.
        let step = self.spread.max(Self::LEAST_SPREAD) / 2;
        // The first sources count alike, so that the start is short.
        self.known = (self.known + 1).min(16);
        self.spread += ((right - usual).abs() - self.spread) / self.known;
        self.usual = Some(bound(usual + (right - usual) / self.known));
        // A game that prepares several frames at once can go on for this
        // source before it hands over the one before.
        let mut near = self.seen.iter().flatten();
        let held = seen.held || near.any(|s| s.held && s.source + 1 == seen.source);
        if !seen.starved(end) {
            self.margin += step / Self::SHARE;
        } else if held {
            // Otherwise an earlier release would not have helped.
            self.margin -= step - step / Self::SHARE;
        }
        self.margin = self.margin.clamp(-longest, self.length.guess());
    }

    /// The batch of `source` finished at `end_ns`.
    pub fn batch_end(&mut self, source: u64, end_ns: i64, frame_ns: i64) {
        if frame_ns <= 0 || self.last.is_some_and(|(last, _)| source <= last) {
            return;
        }
        if let Some((last, at)) = self.last {
            // A pause cannot move the period arbitrarily.
            let longest = self.longest(frame_ns);
            let bound = |v: i64| v.max(MS).min(longest);
            // Ends that nobody saw count as evenly spread. This is when the
            // batch before a source ended.
            let each = (end_ns - at) / (source - last) as i64;
            let before = |s: u64| at + (s - last - 1) as i64 * each;
            let gap = bound(each);
            let known = self.find(source);
            if known.is_some_and(|s| !s.starved(before(source))) {
                self.length.learn(gap);
            } else {
                // The gap contains the time that the GPU was idle. The batch
                // was no longer than it, and no shorter than the rest of it
                // after the hand-over.
                let rest = known.filter(|_| source == last + 1);
                let least = rest.map_or(MS, |s| bound(end_ns - s.ready));
                let guess = self.length.guess();
                let bounded = guess.clamp(least.min(gap), gap);
                if guess != bounded {
                    self.length.learn(bounded);
                }
            }
            for slot in self.next..self.next + self.seen.len() {
                let seen = self.seen[slot % self.seen.len()];
                let missed = last + 2..=source;
                if let Some(seen) = seen.filter(|s| missed.contains(&s.source)) {
                    self.resolve(before(seen.source), seen, frame_ns);
                }
            }
        }
        self.last = Some((source, end_ns));
        if let Some(next) = self.find(source + 1) {
            self.resolve(end_ns, next, frame_ns);
        }
    }

    pub fn arrival(&mut self, arrival: Arrival, frame_ns: i64) {
        if frame_ns <= 0 {
            return;
        }
        for slot in &mut self.seen {
            if slot.is_some_and(|s| s.source == arrival.source) {
                *slot = None;
            }
        }
        self.seen[self.next] = Some(arrival);
        self.next = (self.next + 1) % self.seen.len();
        if let Some((last, end)) = self.last {
            if arrival.source == last + 1 {
                self.resolve(end, arrival, frame_ns);
            }
        }
    }

    /// When the game should start `source`, from what is known now. None
    /// before the first batch end, or when the newest one is far from it. A
    /// game that waits for an older present asks for a source whose batch can
    /// have finished already.
    pub fn release(&self, source: u64) -> Option<Prediction> {
        let (last, end) = self.last?;
        let ahead = source as i64 - last as i64 - 1;
        (-Self::MAX_LAG..Self::MAX_LAG).contains(&ahead).then(|| {
            let end = end + ahead * self.length.guess();
            let release = end + self.usual.unwrap_or(0) + self.margin;
            Prediction { end, release }
        })
    }
}

#[cfg(kani)]
mod proofs;
