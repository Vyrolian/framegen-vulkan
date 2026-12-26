// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! For a game that waits for the GPU itself and still has work to do before it
//! hands the frame over. The GPU then stands still with every release that is
//! early enough, so an idle GPU does not say that the release was too late.
//! This finds the latest release that does not make the frames any later.

use super::toward;

const MS: i64 = 1_000_000;

/// So many of the latest 64 sources must have come late without being held.
const OFTEN: u32 = 32;
/// Sources with the same release that are judged together, after `LAG` that
/// surely started with the one before. `too_late` allows for others.
const GROUP: i64 = 8;
const LAG: i64 = 1;
/// The smallest reserve, in a game that is always equally late.
const LEAST: i64 = 3 * MS / 4;
/// Five halves of a reserve: how much later than the usual release a probe is.
/// Until one came late, they are twice as wide. So the search soon gets far
/// when it begins and after a large change of the load.
const WIDE: i64 = 5;
/// How many reserves a look at an earlier release is away.
const BACK: i64 = 3;
/// Groups until the next probe after the first one that came late. Twice as
/// many after each further one, up to 2 to the power of the second number.
const REST: i64 = 8;
const MOST_FOUND: i64 = 3;
/// Groups between two looks at an earlier release.
const LOOK: i64 = 8;
/// Sources until the next search after one that found nothing. Twice as many
/// after each further one, up to 128 times.
const PAUSE: u32 = 512;
const MOST_FAILED: u32 = 7;
/// How many sources without a hold tell what is usual for the game. A search
/// begins with that, so it must not still contain an older load.
const RECENT: i64 = 8;
/// The same for the noise, which needs more of them.
const CALM: i64 = 32;
/// How many groups the usual lateness knows.
const KNOWN: i64 = 8;

/// How much the lateness usually changes from one source to the next. A
/// single long change counts only as far as it is not one of a kind.
fn noise(usual: i64, change: i64, parts: i64) -> i64 {
    toward(usual, change.abs().min(LEAST + usual), parts)
}

/// What a difference must exceed so that it is not only chance.
fn reserve(noise: i64) -> i64 {
    LEAST + noise * 3 / 4
}

/// How much too late a release was that made the frames come `later`. The
/// first frames of a group do not have it yet, and the ones after them see
/// the delay and start later as well, so only two fifths of it show.
fn too_late(later: i64, wide: i64) -> i64 {
    (later * 5 / 2).clamp(0, wide)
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

/// Measures where the game's own wait ends: a few frames start clearly later,
/// and how much later they come tells how much room there was.
#[derive(Clone, Copy)]
pub(super) struct Search {
    /// The usual offset and the margin from before it.
    pub before: (i64, i64),
    /// The usual margin, and how late the sources come with it.
    margin: i64,
    late: i64,
    /// Groups that `late` knows, at most `KNOWN`.
    known: i64,
    noise: i64,
    last: i64,
    /// How much later (or, negative, earlier) this group starts.
    off: i64,
    /// How much later the latest probe was, and how late its sources came.
    probe: Option<(i64, i64)>,
    /// Probes that came late, at most `MOST_FOUND`.
    found: i64,
    /// Groups until the next probe and until the next look.
    rest: i64,
    look: i64,
    /// Sources in this group, and their lateness together.
    count: i64,
    sum: i64,
}

impl Search {
    fn new(before: (i64, i64), late: i64, noise: i64) -> Self {
        Self {
            before,
            margin: 0,
            late,
            known: 1,
            noise,
            last: late,
            off: WIDE * reserve(noise),
            probe: None,
            found: 0,
            rest: 0,
            look: LOOK,
            count: 0,
            sum: 0,
        }
    }

    pub fn margin(&self) -> i64 {
        self.margin + self.off
    }

    /// A source came `late` after the end of the batch before it. Nothing
    /// moves further than `longest`.
    pub fn learn(&mut self, late: i64, longest: i64) -> Verdict {
        let last = core::mem::replace(&mut self.last, late);
        if self.off == 0 && self.probe.is_none() {
            self.noise = noise(self.noise, late - last, CALM);
        }
        self.count += 1;
        let count = self.count - LAG;
        if count <= 0 {
            return Verdict::Go;
        }
        self.sum += late;
        let reserve = reserve(self.noise);
        let missed = self.sum - count * self.late;
        // A probe that is clearly too late need not go on, nor a load that
        // clearly changed.
        let clear = match self.off {
            1.. => 2 * missed > GROUP * reserve,
            0 => missed.abs() > GROUP * reserve,
            _ => false,
        };
        if count < GROUP && !(clear && count > 1) {
            return Verdict::Go;
        }
        let mean = self.sum / count;
        self.count = 0;
        self.sum = 0;
        let off = core::mem::take(&mut self.off);
        if off > 0 {
            self.probe = Some((off, mean));
            return Verdict::Go;
        }
        if off < 0 {
            self.earlier(mean, -off, longest);
            return Verdict::Go;
        }
        if mean == 0 {
            return Verdict::Done;
        }
        let later = mean - self.late;
        if later > reserve && self.margin > 0 {
            // The GPU has less to do now. It takes back what is too late, but
            // no more than it found, and looks again.
            self.margin = (self.margin - later * 5 / 2).max(0);
            self.known = 1;
            self.found = 0;
            self.rest = 0;
            self.probe = None;
            return Verdict::Go;
        }
        if later > reserve && self.probe.is_some() {
            // It did not even recover from the probe: the game has no time
            // left itself.
            return Verdict::Nothing;
        }
        if later.abs() > reserve {
            return Verdict::Again;
        }
        self.known = (self.known + 1).min(KNOWN);
        self.late = toward(self.late, mean, self.known);
        if let Some((wide, mean)) = self.probe.take() {
            if !self.later(mean, wide, reserve) {
                return Verdict::Nothing;
            }
            self.margin = self.margin.clamp(-longest, longest);
        }
        self.rest -= 1;
        self.look = (self.look - 1).max(0);
        if self.rest < 0 {
            let twice = if self.found == 0 { 2 } else { 1 };
            self.off = WIDE * twice * reserve / 2;
        } else if self.look == 0 {
            self.off = -BACK * reserve;
        }
        Verdict::Go
    }

    /// The sources that started `wide` later came `mean` late. False if there
    /// is no room at all.
    fn later(&mut self, mean: i64, wide: i64, reserve: i64) -> bool {
        let room = wide - too_late(mean - self.late, wide);
        self.rest = 0;
        if self.found == 0 && 2 * room > wide {
            self.margin += wide;
            return true;
        }
        if self.margin <= 0 && room < 2 * reserve {
            return false;
        }
        let first = self.found == 0;
        self.rest = REST << self.found;
        self.found = (self.found + 1).min(MOST_FOUND);
        let more = (room - reserve).max(-reserve);
        // Only the first one may use all of the room that it found.
        self.margin += if more > 0 && !first { more / 2 } else { more };
        true
    }

    /// The sources that started `wide` earlier came `mean` late. If that was
    /// earlier by a good part of it, the usual release is too late.
    fn earlier(&mut self, mean: i64, wide: i64, longest: i64) {
        self.look = LOOK;
        if 2 * too_late(self.late - mean, wide) > wide {
            self.margin = (self.margin - wide).max(-longest);
            self.late = mean;
            self.known = 1;
            self.found = 1;
            self.rest = REST;
            self.off = -wide;
        }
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
    /// When the batch before the latest of them ended, and the usual time
    /// from one such end to the next.
    end: i64,
    usual_gap: i64,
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
    pub fn alone(&mut self, offset: i64, late: i64, (end, longest): (i64, i64)) {
        self.known = (self.known + 1).min(CALM);
        let known = self.known.min(RECENT);
        self.usual = toward(self.usual, offset, known);
        self.usual_late = toward(self.usual_late, late, known);
        let gap = (end - self.end).clamp(0, longest);
        self.usual_gap = toward(self.usual_gap, gap, known);
        self.end = end;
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
        // A GPU that stands still for longer than it works is not the limit.
        self.pause == 0 && self.late.count_ones() >= OFTEN && 2 * self.usual_late < self.usual_gap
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
    const STEP: i64 = WIDE * (LEAST + LONGEST);

    fn any_search() -> Search {
        let search = Search {
            before: (
                any_between(-7 * FAR, 7 * FAR),
                any_between(-LONGEST, LONGEST),
            ),
            margin: any_between(-LONGEST, LONGEST),
            late: any_between(0, LONGEST),
            known: any_between(1, KNOWN),
            noise: any_between(0, LONGEST),
            last: any_between(0, LONGEST),
            off: any_between(-STEP, STEP),
            probe: kani::any::<bool>().then(|| (any_between(1, STEP), any_between(0, LONGEST))),
            found: any_between(0, MOST_FOUND),
            rest: any_between(-1, REST << MOST_FOUND),
            look: any_between(0, LOOK),
            count: any_between(0, LAG + GROUP - 1),
            sum: any_between(0, (GROUP - 1) * LONGEST),
        };
        kani::assume(fine_search(&search));
        search
    }

    fn fine_search(s: &Search) -> bool {
        (-7 * FAR..=7 * FAR).contains(&s.before.0)
            && (-LONGEST..=LONGEST).contains(&s.before.1)
            && (-LONGEST..=LONGEST).contains(&s.margin)
            && (0..=LONGEST).contains(&s.late)
            && (1..=KNOWN).contains(&s.known)
            && (0..=LONGEST).contains(&s.noise)
            && (0..=LONGEST).contains(&s.last)
            && (-STEP..=STEP).contains(&s.off)
            && s.probe.is_none_or(|(wide, mean)| {
                (1..=STEP).contains(&wide) && (0..=LONGEST).contains(&mean)
            })
            && (0..=MOST_FOUND).contains(&s.found)
            && (-1..=REST << MOST_FOUND).contains(&s.rest)
            // A probe that is due begins at once.
            && (s.rest >= 0 || s.off > 0 || s.probe.is_some())
            && (0..=LOOK).contains(&s.look)
            && (0..LAG + GROUP).contains(&s.count)
            && (0..=(s.count - LAG).max(0) * LONGEST).contains(&s.sum)
    }

    pub fn any_own_wait() -> OwnWait {
        OwnWait {
            late: kani::any(),
            usual: any_between(-7 * FAR, 7 * FAR),
            usual_late: any_between(0, LONGEST),
            end: any_between(-2 * FAR, 2 * FAR),
            usual_gap: any_between(0, LONGEST),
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
            && (-2 * FAR..=2 * FAR).contains(&own.end)
            && (0..=LONGEST).contains(&own.usual_gap)
            && (0..=LONGEST).contains(&own.last)
            && (0..=LONGEST).contains(&own.noise)
            && (0..=CALM).contains(&own.known)
            && own.pause <= PAUSE << MOST_FAILED
            && own.failed <= MOST_FAILED
            && (0..=FAR).contains(&own.failed_length)
            && own.search.as_ref().is_none_or(fine_search)
    }

    /// No source overflows a number of the search or takes it out of its
    /// range. A probe that goes on made the frames no later than half a group
    /// of reserves, all of them together.
    #[kani::proof]
    #[kani::solver(kissat)]
    fn a_search_stays_in_its_range() {
        let mut s = any_search();
        let longest = any_between(8 * MS, LONGEST);
        let verdict = s.learn(any_between(0, longest), longest);
        if verdict != Verdict::Go {
            return;
        }
        assert!(fine_search(&s));
        let count = s.count - LAG;
        if s.off > 0 && count > 1 {
            assert!(2 * (s.sum - count * s.late) <= GROUP * reserve(s.noise));
        }
    }
}
