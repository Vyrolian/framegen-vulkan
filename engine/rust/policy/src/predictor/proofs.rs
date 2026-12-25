// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_between, any_up_to};

/// 18 years.
const FAR: i64 = 1 << 59;
const SECOND: i64 = 1_000_000_000;

fn any_arrival(far: i64) -> Arrival {
    Arrival {
        source: any_up_to(1 << 60),
        ready: any_between(-far, far),
        first: any_between(0, far),
        dry: any_between(0, far),
        after: kani::any(),
        held: kani::any(),
    }
}

fn any_length(far: i64) -> Length {
    Length {
        latest: any_between(1, far),
        average: any_between(1, far),
        errors: [any_between(0, far), any_between(0, far)],
    }
}

/// Any history whose times lie in `far`.
fn any_predictor(far: i64) -> Predictor {
    let mut seen = [None; 8];
    for slot in &mut seen {
        if kani::any() {
            *slot = Some(any_arrival(far));
        }
    }
    Predictor {
        length: any_length(far),
        usual: kani::any::<bool>().then(|| any_between(-3 * far, 3 * far)),
        margin: any_between(-3 * far, far),
        spread: any_between(0, 6 * far),
        known: any_between(0, 16),
        last: kani::any::<bool>().then(|| (any_up_to(1 << 60), any_between(0, far))),
        seen,
        next: any_up_to(7) as usize,
    }
}

fn fine(p: &Predictor, far: i64) -> bool {
    let l = &p.length;
    (1..=far).contains(&l.latest)
        && (1..=far).contains(&l.average)
        && l.errors.iter().all(|e| (0..=far).contains(e))
        && p.usual.is_none_or(|u| (-3 * far..=3 * far).contains(&u))
        && (-3 * far..=far).contains(&p.margin)
        && (0..=6 * far).contains(&p.spread)
        && (0..=16).contains(&p.known)
        && p.next < 8
}

/// No history overflows the estimates or leaves their ranges.
#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn a_prediction_stays_in_range() {
    let mut p = any_predictor(FAR);
    let source = any_up_to(1 << 60);
    let frame = any_between(-SECOND, SECOND);
    match kani::any::<u8>() % 3 {
        0 => p.batch_end(source, any_between(0, FAR), frame),
        1 => p.arrival(any_arrival(FAR), frame),
        _ => {
            let _ = p.release(source);
        }
    }
    assert!(fine(&p, FAR));
}

/// A batch that is learned never counts as longer than the time since the
/// batch before it, or 1 ms. The average moves between what it was and what
/// was learned.
#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn a_batch_is_never_longer_than_the_time_it_had() {
    let mut p = any_predictor(FAR);
    let Some((last, at)) = p.last else {
        return;
    };
    let (source, end) = (any_up_to(1 << 60), any_between(0, FAR));
    let before = p.length;
    p.batch_end(source, end, any_between(1, SECOND));
    let after = p.length;
    if source <= last {
        return;
    }
    let gap = ((end - at) / (source - last) as i64).max(MS);
    assert!(after.latest == before.latest || after.latest <= gap);
    let (low, high) = (
        before.average.min(after.latest),
        before.average.max(after.latest),
    );
    assert!((low..=high).contains(&after.average));
}

/// One source, seen with and without the time that the driver blocked it.
/// Leaving that time out can never release the next one earlier, apart from
/// the rounding of the divisions.
#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn a_full_driver_never_makes_the_next_release_earlier() {
    let period = any_between(MS, SECOND);
    let frame = any_between(1, SECOND);
    let longest = 3 * period.max(frame);
    let (mut counted, mut left_out) = (Predictor::new(period), Predictor::new(period));
    let usual = kani::any::<bool>().then(|| any_between(-longest, longest));
    let (margin, spread) = (any_between(-longest, period), any_between(0, 2 * longest));
    let known = any_between(0, 16);
    for p in [&mut counted, &mut left_out] {
        (p.usual, p.margin, p.spread, p.known) = (usual, margin, spread, known);
    }
    let (end, blocked) = (any_between(0, SECOND), any_between(0, SECOND));
    let mut seen = any_arrival(2 * SECOND);
    counted.resolve(end, seen, frame);
    seen.ready -= blocked;
    left_out.resolve(end, seen, frame);
    let offset = |p: &Predictor| p.usual.unwrap_or(0) + p.margin;
    assert!(offset(&left_out) >= offset(&counted) - 1);
}

/// How far the margin moves for a source is fixed before the source is looked
/// at. One that found the GPU idle moves it down by at least four times as
/// much as one that did not moves it up.
#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn an_idle_gpu_weighs_four_times_a_busy_one() {
    let mut p = Predictor::new(any_between(MS, SECOND));
    let longest = 3 * p.length.guess().max(SECOND);
    let (margin, spread) = (
        any_between(-longest, p.length.guess()),
        any_between(0, SECOND),
    );
    (p.margin, p.spread) = (margin, spread);
    p.usual = kani::any::<bool>().then(|| any_between(-SECOND, SECOND));
    let seen = any_arrival(2 * SECOND);
    let end = any_between(0, SECOND);
    let step = spread.max(Predictor::LEAST_SPREAD) / 2;
    p.resolve(end, seen, SECOND);
    let (up, moved) = (step / 5, p.margin - margin);
    if seen.after.is_none() {
        assert!(moved == 0);
    } else if !seen.starved(end) {
        assert!(moved == up || (p.margin == p.length.guess() && moved < up));
    } else if seen.held {
        let down = up - step;
        assert!(down <= -4 * up);
        assert!(moved == down || (p.margin == -longest && moved > down));
    } else {
        assert!(moved == 0);
    }
}

/// A hold is asked for on every wait. It lies at most four batches and the
/// offsets from the newest end, whatever source it is for.
#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn a_hold_stays_near_the_newest_end() {
    let p = any_predictor(FAR);
    let source = any_up_to(1 << 60);
    let Some(hold) = p.release(source) else {
        return;
    };
    let (last, end) = p.last.unwrap();
    assert!(source + 4 > last && source <= last + 4);
    let period = p.length.guess();
    assert!((end - 4 * period..=end + 3 * period).contains(&hold.end));
    let offset = p.usual.unwrap_or(0) + p.margin;
    assert!(hold.release == hold.end + offset);
}
