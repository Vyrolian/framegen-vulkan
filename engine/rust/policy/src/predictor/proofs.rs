// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`. The divisions
//! are proved on their own. Everything above them is then proved for any
//! result that they can have.
use super::*;
use crate::proofs::{any_between, any_up_to};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// Two years.
const FAR: i64 = 1 << 56;
const SECOND: i64 = 1_000_000_000;
/// The limits of the offsets and their spreads that follow from `FAR`.
const OFFSET: i64 = 7 * FAR;
const SPREAD: i64 = 2 * OFFSET;

/// What `toward` can return.
fn any_toward(average: i64, value: i64, parts: i64) -> i64 {
    assert!((1..=32).contains(&parts));
    assert!(average.abs() <= 1 << 61 && value.abs() <= 1 << 61);
    let new = any_between(average.min(value), average.max(value));
    kani::assume(parts > 1 || new == value);
    new
}

/// What `part` can return.
fn any_part(whole: i64, parts: u64) -> i64 {
    assert!((1..=SEEN as u64).contains(&parts));
    assert!(whole.abs() <= 1 << 61);
    let one = any_between(-(1 << 61), 1 << 61);
    kani::assume(one == 0 || (one > 0) == (whole > 0));
    kani::assume((1 << 61) / 8 >= one.abs() || parts == 1);
    kani::assume(one.abs() * parts as i64 <= whole.abs());
    one
}

/// What `resolve` can leave behind.
fn any_resolve(p: &mut Predictor, end: i64, seen: Arrival, frame: i64) {
    assert!(fine_time(end) && fine_arrival(&seen) && frame > 0);
    let after = any_predictor();
    (p.offsets, p.between) = (after.offsets, after.between);
    (p.known, p.margin, p.busy) = (after.known, after.margin, after.busy);
    (p.rights, p.own_wait) = (after.rights, after.own_wait);
}

fn fine_time(at: i64) -> bool {
    (0..=FAR).contains(&at)
}

fn fine_arrival(a: &Arrival) -> bool {
    (-FAR..=FAR).contains(&a.ready)
        && fine_time(a.first)
        && fine_time(a.dry)
        && a.after.is_none_or(|a| (1..=FAR).contains(&a.length))
}

fn any_arrival() -> Arrival {
    let arrival = Arrival {
        source: any_up_to(1 << 60),
        ready: kani::any(),
        first: kani::any(),
        dry: kani::any(),
        after: kani::any::<bool>().then(|| After {
            offset: any_between(-5 * FAR, 5 * FAR),
            length: kani::any(),
        }),
        slept: [Slept::Not, Slept::Deadline, Slept::Prediction][any_up_to(2) as usize],
    };
    kani::assume(fine_arrival(&arrival));
    arrival
}

fn any_length() -> Length {
    Length {
        latest: any_between(1, FAR),
        average: any_between(1, FAR),
        errors: [any_between(0, FAR), any_between(0, FAR)],
    }
}

/// Any history. No source is in it twice.
fn any_predictor() -> Predictor {
    let mut p = Predictor::new(1);
    p.length = any_length();
    for offset in &mut p.offsets {
        *offset = Offset {
            usual: any_between(-OFFSET, OFFSET),
            spread: any_between(0, SPREAD),
        };
    }
    p.between = any_up_to(Predictor::BETWEEN as u64) as usize;
    p.known = any_between(0, KNOWN);
    p.margin = any_between(-3 * FAR, 3 * FAR);
    p.own_wait = own_wait::proofs::any_own_wait();
    p.busy = any_up_to(120) as u32;
    for right in &mut p.rights {
        *right = (any_between(-3 * FAR, 3 * FAR), any_between(0, FAR));
    }
    p.last = kani::any::<bool>().then(|| (any_up_to(1 << 60), any_between(0, FAR)));
    p
}

fn any_seen(p: &mut Predictor) {
    for slot in &mut p.seen {
        *slot = kani::any::<bool>().then(any_arrival);
    }
    p.next = any_up_to(SEEN as u64 - 1) as usize;
    kani::assume(no_source_twice(p));
}

fn no_source_twice(p: &Predictor) -> bool {
    let source = |slot: usize| p.seen[slot].map(|s| s.source);
    let same = |a: usize, b: usize| source(a).is_some() && source(a) == source(b);
    !(0..SEEN).any(|a| (0..a).any(|b| same(a, b)))
}

fn fine(p: &Predictor) -> bool {
    let l = &p.length;
    (1..=FAR).contains(&l.latest)
        && (1..=FAR).contains(&l.average)
        && l.errors.iter().all(|e| (0..=FAR).contains(e))
        && p.offsets
            .iter()
            .all(|o| (-OFFSET..=OFFSET).contains(&o.usual) && (0..=SPREAD).contains(&o.spread))
        && p.between <= Predictor::BETWEEN
        && (0..=KNOWN).contains(&p.known)
        && (-3 * FAR..=3 * FAR).contains(&p.margin)
        && own_wait::proofs::fine(&p.own_wait)
        && p.busy <= 120
        && p.rights.iter().all(|&(right, length)| {
            (-3 * FAR..=3 * FAR).contains(&right) && (0..=FAR).contains(&length)
        })
        && p.next < SEEN
}

/// An average moves towards a value and never past it. The rest of the way is
/// what it was without one part. A larger value never gives a smaller average.
fn an_average_never_moves_past_a_value(parts: i64) {
    let far = 1 << 61;
    let (average, value) = (any_between(-far, far), any_between(-far, far));
    let new = toward(average, value, parts);
    assert!(average.min(value) <= new && new <= average.max(value));
    assert!(parts > 1 || new == value);
    let way = (value - average).abs();
    assert!((value - new).abs() == way - way / parts);
    assert!(toward(average, any_between(value, far), parts) >= new);
}

macro_rules! averages {
    ($($name:ident $parts:literal)*) => {
        $(
            #[kani::proof]
            #[kani::solver(kissat)]
            fn $name() {
                an_average_never_moves_past_a_value($parts);
            }
        )*
        /// Every number of parts that `toward` gets has its proof.
        const _: () = assert!([$($parts),*].len() == KNOWN as usize);
    };
}
averages!(
    an_average_of_1 1 an_average_of_2 2 an_average_of_3 3 an_average_of_4 4
    an_average_of_5 5 an_average_of_6 6 an_average_of_7 7 an_average_of_8 8
    an_average_of_9 9 an_average_of_10 10 an_average_of_11 11 an_average_of_12 12
    an_average_of_13 13 an_average_of_14 14 an_average_of_15 15 an_average_of_16 16
);

#[kani::proof]
#[kani::unwind(10)]
#[kani::solver(kissat)]
fn equal_parts_are_no_more_than_the_whole() {
    let far = 1 << 61;
    let whole = any_between(-far, far);
    for parts in 1..=SEEN as u64 {
        let one = part(whole, parts);
        assert!(one == 0 || (one > 0) == (whole > 0));
        assert!(one.abs() * parts as i64 <= whole.abs());
    }
}

/// No source overflows the offsets or the margin, or takes them out of their
/// ranges.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
#[kani::stub(toward, any_toward)]
fn a_source_leaves_every_number_in_its_range() {
    let mut p = any_predictor();
    any_seen(&mut p);
    p.resolve(any_between(0, FAR), any_arrival(), any_between(1, SECOND));
    assert!(fine(&p));
}

/// Once 16 sources are known, the offset in use is never more than twice as
/// uneven as the best one.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
#[kani::stub(toward, any_toward)]
fn the_offset_in_use_is_at_most_twice_as_uneven_as_the_best() {
    let mut p = any_predictor();
    // `resolve` counts the source first.
    kani::assume(p.known > 0);
    let before = p.between;
    p.learn(any_between(-3 * FAR, 3 * FAR), any_between(1, FAR));
    let used = p.offsets[p.between].spread;
    if p.known == KNOWN {
        assert!(p.offsets.iter().all(|o| used <= 2 * o.spread));
    } else {
        assert!(p.between == before);
    }
}

/// How far the margin moves for a source is fixed before the source is looked
/// at. One that found the GPU idle moves it down by at least eleven times as
/// much as one that did not moves it up, unless 24 or more in a row did not.
/// Then only the limits change it.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
#[kani::stub(toward, any_toward)]
fn an_idle_gpu_weighs_eleven_times_a_busy_one() {
    let mut p = any_predictor();
    any_seen(&mut p);
    // A search decides without this rule.
    p.own_wait.search = None;
    let (margin, step, busy) = (p.margin, p.spread() / 2, p.busy);
    let (seen, end, frame) = (any_arrival(), any_between(0, FAR), any_between(1, SECOND));
    let before = p.find(seen.source.wrapping_sub(1));
    let held = [Some(seen), before]
        .iter()
        .flatten()
        .any(|s| s.slept == Slept::Prediction);
    p.resolve(end, seen, frame);
    if p.own_wait.search.is_some() {
        return;
    }
    let (longest, most) = (p.longest(frame), p.length.guess(p.rules[Rule::Prediction]));
    let up = step / 12;
    let moved = if !seen.starved(end) {
        assert!(p.busy > 0 || seen.after.is_none());
        up * [1, 2, 4, 8, 16, 32][(busy as usize + 1).min(120) / 24]
    } else if held {
        up - step
    } else {
        0
    };
    assert!(step - up >= 11 * up);
    assert!(busy >= 23 || moved <= up);
    if seen.after.is_none() {
        assert!(p.margin == margin);
    } else {
        let margin = (margin + moved).max(p.least_margin());
        assert!(p.margin == margin.clamp(-longest, most));
    }
}

/// The release is never earlier than what one of the latest twelve sources
/// needed, by more than a spread. Only the ends of the range of the margin
/// come before that. This limit never makes it later than all twelve needed.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
fn the_margin_is_not_left_over_from_an_older_load() {
    let p = any_predictor();
    let used = p.offsets[p.between].usual + p.least_margin();
    let needs = |&(right, length): &(i64, i64)| right - p.between as i64 * length;
    assert!(p.rights.iter().any(|r| used == needs(r) - p.spread()));
    assert!(p.rights.iter().all(|r| used < needs(r)));
}

/// The time that the driver blocked a source is left out of `ready`. That can
/// never make the release that would have been right earlier.
#[kani::proof]
#[kani::solver(kissat)]
fn a_full_driver_never_makes_the_right_release_earlier() {
    let mut p = Predictor::new(1);
    p.length = any_length();
    let (end, frame) = (any_between(0, FAR), any_between(1, SECOND));
    let after = any_between(-5 * FAR, 5 * FAR);
    let counted = any_between(0, FAR);
    let left_out = counted - any_between(0, FAR);
    assert!(p.right(after, end - left_out, frame) >= p.right(after, end - counted, frame));
}

/// A batch end changes the length and what `resolve` changes, and keeps all of
/// it in range.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
#[kani::stub(toward, any_toward)]
#[kani::stub(part, any_part)]
#[kani::stub(Predictor::resolve, any_resolve)]
fn a_batch_end_leaves_every_number_in_its_range() {
    let mut p = any_predictor();
    any_seen(&mut p);
    // The ends come in the order of time.
    let end = any_between(p.last.map_or(0, |(_, at)| at), FAR);
    p.batch_end(any_up_to(1 << 60), end, any_between(-SECOND, SECOND));
    assert!(fine(&p));
}

/// A batch that is learned never counts as longer than the time since the
/// batch before it, or 1 ms. The average moves between what it was and what
/// was learned. After a longer pause nothing is learned.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
#[kani::stub(toward, any_toward)]
#[kani::stub(Predictor::resolve, any_resolve)]
fn a_batch_is_never_longer_than_the_time_it_had() {
    let mut p = any_predictor();
    any_seen(&mut p);
    let (last, at) = (any_up_to(1 << 60), any_between(0, FAR));
    p.last = Some((last, at));
    let parts = any_up_to(9);
    let end = any_between(at, FAR);
    let before = p.length;
    p.batch_end(last + parts, end, any_between(1, SECOND));
    let after = p.length;
    let same = after.latest == before.latest && after.average == before.average;
    if !(1..=8).contains(&parts) {
        assert!(same);
        return;
    }
    let had = (end - at).max(MS * parts as i64);
    assert!(same || after.latest * parts as i64 <= had);
    let (low, high) = (
        before.average.min(after.latest),
        before.average.max(after.latest),
    );
    assert!(same || (low..=high).contains(&after.average));
}

static WATCHED: AtomicU64 = AtomicU64::new(0);
static TIMES: AtomicU32 = AtomicU32::new(0);

/// How long the parts are does not matter for the count.
fn some_part(_: i64, parts: u64) -> i64 {
    assert!((1..=SEEN as u64).contains(&parts));
    any_between(-FAR, FAR)
}

/// Counts how often the watched source is resolved.
fn count_resolve(_: &mut Predictor, _: i64, seen: Arrival, _: i64) {
    if seen.source == WATCHED.load(Relaxed) {
        TIMES.fetch_add(1, Relaxed);
    }
}

/// Every source is resolved as soon as the end of the batch before it is
/// known, or passed, and only then. The newest end only moves on, so no source
/// counts twice.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
#[kani::stub(toward, any_toward)]
#[kani::stub(part, some_part)]
#[kani::stub(Predictor::resolve, count_resolve)]
fn every_source_counts_once() {
    let mut p = any_predictor();
    any_seen(&mut p);
    let source = any_up_to(1 << 60);
    WATCHED.store(source, Relaxed);
    let last = p.last;
    // Whether the end of the batch before a source is known or passed.
    let known = |last: Option<(u64, i64)>| last.is_some_and(|(l, _)| source <= l + 1);
    let times = || TIMES.load(Relaxed);
    if kani::any() {
        let here = p.find(source).is_some();
        let (ended, at) = (
            any_up_to(1 << 60),
            any_between(last.map_or(0, |l| l.1), FAR),
        );
        p.batch_end(ended, at, any_between(1, SECOND));
        assert!(p.last.map(|l| l.0) >= last.map(|l| l.0));
        // After a pause or at first, those before the end are only passed.
        let near = source == ended + 1 || last.is_some_and(|(l, _)| ended <= l + 8);
        let now = here && near && !known(last) && known(p.last);
        assert!(times() == u32::from(now));
    } else {
        let mut arrival = any_arrival();
        arrival.source = source;
        p.arrival(arrival, any_between(1, SECOND));
        assert!(p.last == last && no_source_twice(&p) && fine(&p));
        assert!(p.find(source).is_some());
        let next = last.is_some_and(|(l, _)| source == l + 1);
        assert!(times() == u32::from(next));
    }
}

/// A hold is asked for on every wait. It lies at most four batches and the
/// offset from the newest end, whatever source it is for.
#[kani::proof]
#[kani::unwind(14)]
#[kani::solver(kissat)]
fn a_hold_stays_near_the_newest_end() {
    let p = any_predictor();
    let source = any_up_to(1 << 60);
    let Some(hold) = p.release(source) else {
        return;
    };
    let (last, end) = p.last.unwrap();
    assert!(source + 4 > last);
    // A clipped hold has exactly the timing of the last predictable source.
    if source > last + 4 {
        let limit = p.release(last + 4).unwrap();
        assert!(
            hold.end == limit.end && hold.release == limit.release && hold.length == limit.length
        );
    }
    let period = p.length.guess(p.rules[Rule::Prediction]);
    assert!(hold.length == period);
    assert!((end - 4 * period..=end + 3 * period).contains(&hold.end));
    let between = p.between as i64 * period;
    let offset = between + p.offsets[p.between].usual + p.margin;
    assert!(hold.release == hold.end + offset);
    // What the arrival then says about it fits what the proofs above assume.
    let after = hold.after(any_between(0, FAR));
    assert!(after.is_some() == (source <= last + 4));
    if let Some(after) = after {
        assert!(after.offset.abs() <= 5 * FAR && (1..=FAR).contains(&after.length));
    }
}
