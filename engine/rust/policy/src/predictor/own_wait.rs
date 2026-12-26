// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! For a game that waits for the GPU itself and still has work to do before it
//! hands the frame over. The GPU then stands still with every release that is
//! early enough, so an idle GPU does not say that the release was too late.
//! This finds the latest release that does not make the frames any later.

use super::toward;

const MS: i64 = 1_000_000;

/// So many of the latest 64 sources must have come late without being held.
const OFTEN: u32 = 16;
/// Sources with the same release that are judged together, after `LAG` that
/// can still have started with the one before.
const BLOCK: i64 = 16;
const LAG: i64 = 2;
/// The smallest step between releases, in a game that is always equally late.
const LEAST: i64 = 3 * MS / 4;
/// How many steps of the smallest size the first ones have, and the largest.
const FIRST: i64 = 2;
const MOST: i64 = 8;
/// Blocks between the trials of a later release, after the first ones. After
/// every second of these blocks follows the trial of an earlier one.
const REST: u32 = 32;
/// Sources until the next search after one that found nothing. Twice as many
/// after each further one, up to 128 times.
const PAUSE: u32 = 128;
const MOST_FAILED: u32 = 7;
/// How many sources without a hold tell what is usual for the game. A search
/// begins with that, so it must not still contain an older load.
const RECENT: i64 = 8;
/// The same for the noise, which needs more of them.
const CALM: i64 = 32;
/// One block in so many moves the usual lateness of a search. The first ones
/// count alike.
const KNOWN: i64 = 4;

/// How much the lateness usually changes from one source to the next. A
/// single long change counts only as far as it is not one of a kind.
fn noise(usual: i64, change: i64, parts: i64) -> i64 {
    toward(usual, change.abs().min(LEAST + usual), parts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Go,
    /// The game is no longer late, so its lateness tells enough.
    Done,
    /// Each later release made the frames later: nothing waits before them.
    Nothing,
    /// The frames come at another time than before, but not because of the
    /// release. What it found belongs to a load that is gone.
    Again,
}

#[derive(Clone, Copy)]
pub(super) struct Search {
    /// The usual offset and the margin from before it.
    pub before: (i64, i64),
    /// The latest margin that did not make the frames later.
    good: i64,
    /// How late they come with it, and how much that changes.
    late: i64,
    noise: i64,
    /// How much later the trial is.
    step: i64,
    /// Blocks until the next trial. Zero in one.
    rest: u32,
    /// How much earlier the trial of an earlier release is. Zero without one.
    back: i64,
    /// Blocks that `late` knows, at most `KNOWN`.
    known: i64,
    /// Sources in this block, their lateness together and the last one's.
    count: i64,
    sum: i64,
    last: i64,
    /// How much later than usual the held ones of them came together.
    over: i64,
}

impl Search {
    /// Without a hold they come `late`. The first trial is an earlier release
    /// than the game's own, so it must not make them any later.
    fn new(before: (i64, i64), late: i64, noise: i64) -> Self {
        let first = FIRST * (LEAST + noise);
        Self {
            before,
            good: -2 * first,
            late,
            noise,
            step: first,
            rest: 0,
            back: 0,
            known: 1,
            count: 0,
            sum: 0,
            last: late,
            over: 0,
        }
    }

    pub fn margin(&self) -> i64 {
        self.good - self.back + if self.rest == 0 { self.step } else { 0 }
    }

    /// The smallest step, so that its effect is more than chance.
    fn least(&self) -> i64 {
        LEAST + self.noise
    }

    /// A source came `late` after the end of the batch before it. `held`: the
    /// release delayed it or the one before. Nothing moves further than
    /// `longest`.
    pub fn learn(&mut self, late: i64, held: bool, longest: i64) -> Verdict {
        let last = core::mem::replace(&mut self.last, late);
        self.count += 1;
        let count = self.count - LAG;
        if count <= 0 {
            return Verdict::Go;
        }
        self.sum += late;
        if self.rest == 0 {
            // Whatever nobody held is not late because of the trial.
            self.over += if held { late - self.late } else { 0 };
            if 2 * self.over > 3 * self.step {
                return self.too_late();
            }
        } else if self.back == 0 {
            self.noise = noise(self.noise, late - last, CALM);
            let more = late.min(last) - self.late;
            if count > 1 && more > self.least() {
                // The load changed. Two sources in a row agree on this much.
                self.good = (self.good - more).max(-longest);
                self.step = more;
                self.pause();
                return Verdict::Go;
            }
        }
        if count < BLOCK {
            return Verdict::Go;
        }
        let mean = self.sum / BLOCK;
        self.next();
        if self.back > 0 {
            self.earlier(mean, longest);
            return Verdict::Go;
        }
        if (mean - self.late).abs() > LEAST {
            return Verdict::Again;
        }
        if self.rest == 0 {
            self.good = (self.good + self.step).min(longest);
            // The first two only bring back the game's own time.
            if self.good > 0 {
                self.step = (2 * self.step).min(MOST * self.least());
            }
        } else if mean == 0 {
            return Verdict::Done;
        } else {
            self.rest -= 1;
            if self.rest % 2 == 1 {
                self.back = self.least();
            }
            self.step = self.step.max(self.least());
        }
        self.known = (self.known + 1).min(KNOWN);
        self.late = toward(self.late, mean, self.known);
        Verdict::Go
    }

    /// An earlier release is better if the frames come earlier by a good part
    /// of it. Then an even earlier one can be better still.
    fn earlier(&mut self, mean: i64, longest: i64) {
        if 4 * (self.late - mean) > self.back {
            self.good = (self.good - self.back).max(-longest);
            self.late = mean;
            self.back = (2 * self.back).min(longest);
        } else {
            self.back = 0;
        }
    }

    fn too_late(&mut self) -> Verdict {
        self.step /= 2;
        self.next();
        if self.step < self.least() {
            if self.good <= 0 {
                return Verdict::Nothing;
            }
            self.step = self.least();
            self.pause();
        }
        Verdict::Go
    }

    fn pause(&mut self) {
        self.rest = REST;
        self.next();
    }

    fn next(&mut self) {
        self.count = 0;
        self.sum = 0;
        self.over = 0;
    }
}

/// Notices such a game.
#[derive(Clone, Copy, Default)]
pub(super) struct OwnWait {
    /// The latest 64 sources: a set bit came late without being held.
    late: u64,
    /// The offset with which the game goes on when nobody holds it, and how
    /// late its sources come then.
    pub usual: i64,
    usual_late: i64,
    /// How late the latest of them came, and how much that usually changes.
    last: i64,
    noise: i64,
    /// How many sources these know, at most `CALM`.
    known: i64,
    /// Sources until the next search, and how many found nothing.
    pause: u32,
    failed: u32,
    /// The usual length of a batch when the last one found nothing.
    failed_length: i64,
    pub search: Option<Search>,
}

impl OwnWait {
    /// Nobody held the game for a source. The first ones count alike.
    pub fn alone(&mut self, offset: i64, late: i64) {
        self.known = (self.known + 1).min(CALM);
        let known = self.known.min(RECENT);
        self.usual = toward(self.usual, offset, known);
        self.usual_late = toward(self.usual_late, late, known);
        self.noise = noise(self.noise, late - self.last, self.known);
        self.last = late;
    }

    /// Whether to search from now on, when batches usually have this `length`.
    pub fn notice(&mut self, late: bool, length: i64) -> bool {
        self.late = self.late << 1 | u64::from(late);
        self.pause = self.pause.saturating_sub(1);
        // A game that is the limit itself still is with less work for the GPU,
        // but maybe not with this much more.
        if 2 * length > 3 * self.failed_length {
            self.pause = 0;
        }
        self.pause == 0 && self.late.count_ones() >= OFTEN
    }

    pub fn begin(&mut self, before: (i64, i64)) {
        self.search = Some(Search::new(before, self.usual_late, self.noise));
    }

    pub fn end(&mut self, failed: bool, length: i64) {
        self.search = None;
        self.late = 0;
        self.failed = if failed {
            (self.failed + 1).min(MOST_FAILED)
        } else {
            0
        };
        self.pause = if failed { PAUSE << self.failed } else { 0 };
        self.failed_length = length;
    }
}

#[cfg(kani)]
pub(super) mod proofs {
    use super::*;
    use crate::proofs::{any_between, any_up_to};

    /// Two years, as in the proofs of the predictor.
    const FAR: i64 = 1 << 56;
    const LONGEST: i64 = 3 * FAR;
    const STEP: i64 = MOST * (LEAST + LONGEST);
    /// A search begins this far before the game's own time.
    const FIRST_GOOD: i64 = -2 * FIRST * (LEAST + LONGEST);

    fn any_search() -> Search {
        let search = Search {
            before: (
                any_between(-7 * FAR, 7 * FAR),
                any_between(-LONGEST, LONGEST),
            ),
            good: any_between(FIRST_GOOD, LONGEST),
            late: any_between(0, LONGEST),
            noise: any_between(0, LONGEST),
            step: any_between(LEAST, STEP),
            rest: any_up_to(u64::from(REST)) as u32,
            back: any_between(0, STEP),
            count: any_between(0, LAG + BLOCK - 1),
            sum: any_between(0, (BLOCK - 1) * LONGEST),
            last: any_between(0, LONGEST),
            known: any_between(1, KNOWN),
            over: any_between(-(BLOCK - 1) * LONGEST, STEP * 3 / 2),
        };
        kani::assume(fine_search(&search));
        search
    }

    fn fine_search(s: &Search) -> bool {
        (-7 * FAR..=7 * FAR).contains(&s.before.0)
            && (-LONGEST..=LONGEST).contains(&s.before.1)
            && (FIRST_GOOD..=LONGEST).contains(&s.good)
            && (0..=LONGEST).contains(&s.late)
            && (0..=LONGEST).contains(&s.noise)
            && (LEAST..=STEP).contains(&s.step)
            && s.rest <= REST
            && (0..=STEP).contains(&s.back)
            && (0..LAG + BLOCK).contains(&s.count)
            && (0..=(s.count - LAG).max(0) * LONGEST).contains(&s.sum)
            && (0..=LONGEST).contains(&s.last)
            && (1..=KNOWN).contains(&s.known)
            && (-(s.count - LAG).max(0) * LONGEST..=STEP * 3 / 2).contains(&s.over)
    }

    pub fn any_own_wait() -> OwnWait {
        OwnWait {
            late: kani::any(),
            usual: any_between(-7 * FAR, 7 * FAR),
            usual_late: any_between(0, LONGEST),
            last: any_between(0, LONGEST),
            noise: any_between(0, LONGEST),
            known: any_between(0, CALM),
            pause: any_up_to(u64::from(PAUSE << MOST_FAILED)) as u32,
            failed: any_up_to(u64::from(MOST_FAILED)) as u32,
            failed_length: any_between(0, FAR),
            search: kani::any::<bool>().then(any_search),
        }
    }

    pub fn fine(own: &OwnWait) -> bool {
        (-7 * FAR..=7 * FAR).contains(&own.usual)
            && (0..=LONGEST).contains(&own.usual_late)
            && (0..=LONGEST).contains(&own.last)
            && (0..=LONGEST).contains(&own.noise)
            && (0..=CALM).contains(&own.known)
            && own.pause <= PAUSE << MOST_FAILED
            && own.failed <= MOST_FAILED
            && (0..=FAR).contains(&own.failed_length)
            && own.search.as_ref().is_none_or(fine_search)
    }

    /// No source overflows a number of the search or takes it out of its
    /// range. Within a block only a load that got slower moves the release,
    /// and only to an earlier one. A trial that goes on was no more than one
    /// and a half steps too late altogether.
    #[kani::proof]
    #[kani::solver(kissat)]
    fn a_search_stays_in_its_range() {
        let mut s = any_search();
        let old = s;
        let longest = any_between(8 * MS, LONGEST);
        kani::assume(old.good <= longest);
        let verdict = s.learn(any_between(0, longest), kani::any(), longest);
        if verdict != Verdict::Go {
            return;
        }
        assert!(fine_search(&s));
        // The predictor never uses a margin below `-longest`.
        assert!(old.count + 1 >= LAG + BLOCK || s.good <= old.good.max(-longest));
        if s.rest == 0 && s.count > LAG {
            assert!(2 * s.over <= 3 * s.step);
        }
    }
}
