// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Predicts when a game at the GPU's limit should start its next frame: so
//! late that its input is fresh, and early enough that the GPU does not run
//! dry. Absolute times and signed durations are nanoseconds.

mod own_wait;
use crate::tuning::{Rule, Rules};

use own_wait::{OwnWait, Verdict};

const MS: i64 = 1_000_000;
/// How many batches or sources an average knows.
const KNOWN: i64 = 16;
/// How many arrivals are kept.
const SEEN: usize = 8;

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
    /// When the game last went on after a wait before the hand-over. That can
    /// have been for a later source. None when it did not wait for one.
    pub after: Option<After>,
    /// The strongest that the game slept for since the source before. How late
    /// its thread woke up does not matter.
    pub slept: Slept,
}

/// What a sleep of the game was for. The later one is the stronger one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slept {
    #[default]
    Not,
    /// The cap chose when the game went on.
    Deadline,
    /// The predicted release did.
    Prediction,
}

/// When the game should start a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prediction {
    /// The end of the batch before it, as far as anyone knows.
    pub end: i64,
    /// The length of a batch.
    pub length: i64,
    pub release: i64,
    /// The release is for an earlier source at the prediction limit.
    clipped: bool,
}

/// When the game went on, as the prediction of that moment saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct After {
    /// From the end that it assumed.
    pub offset: i64,
    /// The length of a batch that it assumed.
    pub length: i64,
}

impl Prediction {
    /// A clipped release can still bound a sleep, but its end belongs to
    /// another source. Learning from it would count the missing batches as
    /// time the game should wait.
    pub fn after(&self, at: i64) -> Option<After> {
        (!self.clipped).then(|| After {
            offset: at - self.end,
            length: self.length,
        })
    }
}

impl Arrival {
    /// Whether the GPU had nothing to do before or during this source, when
    /// the batch before it ended at `end`.
    fn starved(&self, end: i64) -> bool {
        self.late(end) > 0
    }

    /// For how long the GPU had nothing to do by then, or negative.
    fn late(&self, end: i64) -> i64 {
        self.first.max(self.dry) - end
    }
}

/// Move an average by one part in `parts` of the way to a new value.
fn toward(average: i64, value: i64, parts: i64) -> i64 {
    average + (value - average) / parts
}

/// One of up to `SEEN` equal parts.
fn part(whole: i64, parts: u64) -> i64 {
    whole / parts as i64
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

    fn guess(&self, mode: u8) -> i64 {
        if mode == 2 {
            return self.latest;
        }
        if mode == 3 {
            return self.average;
        }
        let [latest, average] = self.errors;
        if latest < average {
            self.latest
        } else {
            self.average
        }
    }

    fn learn(&mut self, length: i64, parts: i64) {
        for (error, guess) in self.errors.iter_mut().zip([self.latest, self.average]) {
            *error = toward(*error, (length - guess).abs(), parts);
        }
        self.latest = length;
        self.average = toward(self.average, length, parts);
    }
}

/// From the end of the batch before a source, and some more batches, to the
/// release with which the source would have arrived exactly at that end.
#[derive(Clone, Copy, Default)]
struct Offset {
    usual: i64,
    /// How far single sources are from it, on average.
    spread: i64,
}

impl Offset {
    /// The first sources count alike, so that the start is short.
    fn learn(&mut self, right: i64, known: i64) {
        if known == 1 {
            self.usual = right;
        }
        self.spread = toward(self.spread, (right - self.usual).abs(), known);
        self.usual = toward(self.usual, right, known);
    }
}

pub struct Predictor {
    rules: Rules,
    /// The length of a batch on a busy GPU.
    length: Length,
    /// A game that prepares several frames at once goes on while the GPU still
    /// has whole frames before it. When the load changes, the right release
    /// moves by the length of that many batches. The game does not tell how
    /// many there are, so this has an offset for each number of them.
    offsets: [Offset; Self::BETWEEN + 1],
    /// The number whose offset holds best.
    between: usize,
    /// How many sources the offsets know, at most `KNOWN`.
    known: i64,
    /// How much later than that to release. Negative: earlier.
    margin: i64,
    /// How many sources in a row did not find the GPU idle, at most `MOST`.
    busy: u32,
    /// The offsets that would have been right for the latest sources, each
    /// with the length of a batch that its prediction assumed. Zero at first.
    rights: [(i64, i64); Self::SHARE],
    own_wait: OwnWait,
    last: Option<(u64, i64)>,
    /// The latest sources.
    seen: [Option<Arrival>; SEEN],
    next: usize,
}

impl Predictor {
    const MAX_LAG: i64 = 4;
    const BETWEEN: usize = 4;
    /// One source in this many may find the GPU idle. An idle millisecond
    /// then counts as much as ten to eleven milliseconds of delay.
    const SHARE: usize = 12;
    /// After each row of this many busy sources the margin rises twice as
    /// fast, up to 32 times. If the margin were right, only one row in eight
    /// would get this long.
    const LONG: u32 = 2 * Self::SHARE as u32;
    const MOST: u32 = 5 * Self::LONG;

    pub fn new(period_ns: i64) -> Self {
        Self::configured(period_ns, Rules::DEFAULT)
    }

    pub fn configured(period_ns: i64, rules: Rules) -> Self {
        Self {
            rules,
            length: Length::new(period_ns),
            offsets: Default::default(),
            between: 0,
            known: 0,
            margin: 0,
            busy: 0,
            rights: [(0, 0); Self::SHARE],
            own_wait: OwnWait::default(),
            last: None,
            seen: [None; SEEN],
            next: 0,
        }
    }

    /// The newest source whose batch has finished, and when.
    pub fn last(&self) -> Option<(u64, i64)> {
        self.last
    }

    fn find(&self, source: u64) -> Option<Arrival> {
        self.seen
            .iter()
            .flatten()
            .copied()
            .find(|s| s.source == source)
    }

    fn spread(&self) -> i64 {
        self.offsets[self.between]
            .spread
            .max(i64::from(self.rules[Rule::SpreadFloor]) * (MS / 20))
    }

    /// The offsets stay within this. A game can wait for a present that is
    /// several frames older.
    fn longest(&self, frame: i64) -> i64 {
        3 * self.length.guess(self.rules[Rule::Prediction]).max(frame)
    }

    /// The offset that would have been right for a source: the one that the
    /// game really went on with, and what was left at its arrival. If that one
    /// was for a source L later, the average answers to its own changes L
    /// sources late. A 16th is stable for that up to L = 24.
    fn right(&self, offset: i64, left: i64, frame: i64) -> i64 {
        let longest = self.longest(frame);
        let bound = |v: i64| v.clamp(-longest, longest);
        bound(bound(offset) + bound(left))
    }

    /// The game should have gone on `right` after the end that it assumed,
    /// when it assumed batches of this length.
    fn learn(&mut self, right: i64, length: i64) {
        self.rights.copy_within(..Self::SHARE - 1, 1);
        self.rights[0] = (right, length);
        for (between, offset) in (0..).zip(&mut self.offsets) {
            offset.learn(right - between * length, self.known);
        }
        // Without a change of the load all of them are as good. Another one
        // has to be twice as good, or noise would choose.
        let spread = |n: usize| self.offsets[n].spread;
        let best = (0..=Self::BETWEEN).min_by_key(|&n| spread(n)).unwrap_or(0);
        if self.known == KNOWN && 2 * spread(best) < spread(self.between) {
            self.between = best;
        }
    }

    /// The batch before this source ended at `end`.
    fn resolve(&mut self, end: i64, seen: Arrival, frame: i64) {
        let Some(after) = seen.after else {
            return;
        };
        // A game that prepares several frames at once can go on for this
        // source before it hands over the one before.
        let before = self.find(seen.source.wrapping_sub(1));
        let slept = seen.slept.max(before.map_or(Slept::Not, |s| s.slept));
        let step = before.map_or(self.own_wait.usual_step, |s| seen.ready - s.ready);
        if self.rules[Rule::OwnWait] != 0
            && self.waits_itself((end, seen.late(end)), slept, after, (frame, step))
        {
            return;
        }
        let right = self.right(after.offset, end - seen.ready, frame);
        // Settles where one source in SHARE finds the GPU idle. The step must
        // not depend on this source, or the share would.
        let step = self.spread() / 2;
        self.known = (self.known + 1).min(KNOWN);
        self.learn(right, after.length);
        let up = step / i64::from(self.rules[Rule::IdleShare]);
        if !seen.starved(end) {
            // A game that waits for the GPU before its hand-over arrives in
            // time with every release, so nothing tells how far it is off.
            self.busy = (self.busy + 1).min(Self::MOST);
            self.margin += up << (self.busy / Self::LONG);
        } else {
            self.busy = 0;
            // Otherwise an earlier release would not have helped.
            if slept == Slept::Prediction {
                self.margin -= step - up;
            }
        }
        // After a large jump the first limit can lie above the last one.
        let (longest, most) = (
            self.longest(frame),
            self.length.guess(self.rules[Rule::Prediction]),
        );
        self.margin = self.margin.max(self.least_margin()).clamp(-longest, most);
    }

    /// Whether the search decides about the margin instead of the share of
    /// sources that find the GPU idle.
    fn waits_itself(
        &mut self,
        (end, late): (i64, i64),
        slept: Slept,
        after: After,
        (frame, step): (i64, i64),
    ) -> bool {
        let longest = self.longest(frame);
        let length = self.length.average;
        let own = &mut self.own_wait;
        let waited = late > 0;
        let (late, step) = (late.clamp(0, longest), step.max(0));
        if own.search.is_none() {
            if slept == Slept::Not {
                let offset = after.offset.clamp(-longest, longest);
                let between = self.between as i64 * after.length;
                own.alone(offset - between, late, (end, longest), step);
            }
            if !own.notice(waited && slept == Slept::Not, length) || self.known < KNOWN {
                return false;
            }
            let usual = &mut self.offsets[self.between].usual;
            own.begin((*usual, self.margin));
            *usual = own.usual;
            let margin = own.search.map_or(0, |s| s.margin());
            self.margin = margin.clamp(-longest, longest);
            return true;
        }
        // The cap made this one late, not the margin.
        if slept == Slept::Deadline {
            return true;
        }
        let verdict = own.learn(late, step, longest);
        let Some(search) = own.search else {
            return true;
        };
        self.margin = search.margin().clamp(-longest, longest);
        if matches!(verdict, Verdict::Nothing | Verdict::Again) {
            (self.offsets[self.between].usual, self.margin) = search.before;
        }
        if verdict != Verdict::Go {
            own.end(verdict == Verdict::Nothing, length);
        }
        true
    }

    /// Only one source in SHARE may need a release that is earlier than the
    /// one in use. So it need not be earlier than what the latest SHARE of
    /// them needed, with one spread in reserve. A lower margin is left over
    /// from a load that is gone.
    fn least_margin(&self) -> i64 {
        let between = self.between as i64;
        let needed = |&(right, length): &(i64, i64)| right - between * length;
        let least = self.rights.iter().map(needed).min().unwrap_or(0);
        least - self.offsets[self.between].usual - self.spread()
    }

    /// The batch of `source` finished at `end_ns`.
    pub fn batch_end(&mut self, source: u64, end_ns: i64, frame_ns: i64) {
        if frame_ns <= 0 || self.last.is_some_and(|(last, _)| source <= last) {
            return;
        }
        // After a longer pause nothing is known about the time in between.
        let recent = |last: &(u64, i64)| source - last.0 <= SEEN as u64;
        if let Some((last, at)) = self.last.filter(recent) {
            // A pause cannot move the period arbitrarily.
            let longest = self.longest(frame_ns);
            let bound = |v: i64| v.max(MS).min(longest);
            // Ends that nobody saw count as evenly spread. This is when the
            // batch before a source ended.
            let each = part(end_ns - at, source - last);
            let before = |s: u64| at + (s - last - 1) as i64 * each;
            let gap = bound(each);
            let known = self.find(source);
            if known.is_some_and(|s| !s.starved(before(source))) {
                self.length
                    .learn(gap, i64::from(self.rules[Rule::GpuHistory]));
            } else {
                // The gap contains the time that the GPU was idle. The batch
                // was no longer than it, and no shorter than the rest of it
                // after the hand-over.
                let rest = known.filter(|_| source == last + 1);
                let least = rest.map_or(MS, |s| bound(end_ns - s.ready));
                let guess = self.length.guess(self.rules[Rule::Prediction]);
                let bounded = guess.clamp(least.min(gap), gap);
                if guess != bounded {
                    self.length
                        .learn(bounded, i64::from(self.rules[Rule::GpuHistory]));
                }
            }
            for missed in last + 2..=source {
                if let Some(seen) = self.find(missed) {
                    self.resolve(before(missed), seen, frame_ns);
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
    /// before the first batch end, or long after the batch of this source. A
    /// game that waits for an older present asks for a source whose batch can
    /// have finished already. A game that prepares several frames at once can
    /// ask for one far ahead. It must not start before the farthest one that
    /// can be predicted, and each batch that ends brings it closer.
    pub fn release(&self, source: u64) -> Option<Prediction> {
        if self.rules[Rule::Prediction] == 0 {
            return None;
        }
        let (last, end) = self.last?;
        let requested = source as i64 - last as i64 - 1;
        let ahead = requested.min(Self::MAX_LAG - 1);
        (ahead >= -Self::MAX_LAG).then(|| {
            let length = self.length.guess(self.rules[Rule::Prediction]);
            let end = end + ahead * length;
            // Before the first source the next one counts as in time.
            let between = self.between as i64 * length;
            let release = end + between + self.offsets[self.between].usual + self.margin;
            Prediction {
                end,
                length,
                release,
                clipped: requested > ahead,
            }
        })
    }
}

#[cfg(kani)]
mod proofs;
