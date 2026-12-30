// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_between, any_time, any_up_to};
use core::sync::atomic::{AtomicI64, Ordering::Relaxed};

/// A step at one output per second.
const SLOWEST: i64 = 1_000_000_000;

/// Admission can only correct toward the usual interval, and by at most
/// the wait on the side that can account for the difference.
#[kani::proof]
fn correction_never_exceeds_the_observed_wait() {
    let (elapsed, previous, current, usual): (u64, u64, u64, u64) = kani::any();
    let covered = covered_ns(elapsed, previous, current, usual);
    if elapsed >= usual {
        assert_eq!(covered, elapsed - previous.min(elapsed - usual));
    } else {
        assert_eq!(covered, elapsed + current.min(usual - elapsed));
    }
}

fn any_batch() -> Batch {
    let real = kani::any();
    let step_ns = any_up_to(PAUSE);
    kani::assume(step_ns >= 1_000_000);
    Batch {
        samples: Plan::fixed(any_up_to(MAX as u64) as usize).unwrap(),
        real,
        step_ns,
        span_ns: any_up_to(PAUSE),
        early_ns: any_between(-(PAUSE as i64), PAUSE as i64),
        restart: kani::any(),
        exact: kani::any(),
    }
}

fn any_display() -> Display {
    let calm = any_up_to(CALM.into()) as u8;
    let seen = any_up_to(u64::from(WINDOW << calm) - 1) as u8;
    Display {
        slot: kani::any::<bool>().then(any_time),
        spare: kani::any::<bool>().then(|| any_time().ns()),
        seen,
        calm,
        excess: any_time().ns(),
        raised: any_time().ns(),
        added: any_time().ns(),
        rest: any_up_to(RECUR.into()) as u8,
        hitch: kani::any::<bool>().then(|| any_up_to(CALM.into()) as u8),
        work: kani::any::<bool>().then(|| any_time().ns()),
        pending: kani::any::<bool>().then(|| (any_up_to(WINDOW.into()) as u8, any_time().ns())),
    }
}

/// Several misses in one batch cannot stack or confirm each other. When
/// the real frame is already late, its actual departure wins exactly once.
#[kani::proof]
#[kani::solver(kissat)]
fn tail_correction_needs_two_batches_and_is_bounded() {
    let mut display = any_display();
    let (slot, sent) = (any_time(), any_time());
    let step = any_between(1_000_000, PAUSE as i64) as u64;
    display.slot = Some(slot);
    let pending = display.pending;
    let (s1, t1, s2, t2) = (any_time(), any_time(), any_time(), any_time());
    let mut tail = Tail::default();
    tail.observe(s1, t1);
    tail.observe(s2, t2);
    display.sent_with_tail(sent, step, tail);
    let next = display.slot.unwrap();
    if sent.since(slot) > step / 2 {
        assert_eq!(next, sent);
        assert!(display.pending.is_none());
    } else {
        let late = t1.since(s1).max(t2.since(s2));
        let previous = pending.map_or(0, |(_, by)| by);
        assert_eq!(next, slot + late.min(previous).min(step / 2));
        assert!(next >= slot && next.since(slot) <= step / 2);
    }
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn steady_real_spacing_preserves_the_output_count() {
    let batch = any_batch();
    let spacing = if kani::any() {
        Spacing::Even
    } else {
        Spacing::Grid
    };
    let result = batch.ending_on_real(spacing);
    assert_eq!(batch.outputs(), result.outputs());
    assert!(result.samples.len() <= batch.samples.len());
    assert!(!batch.exact || batch.outputs() == 0 || result.real);
    assert_eq!(result.step_ns, batch.step_ns);
    assert_eq!(result.span_ns, batch.span_ns);
    assert_eq!(result.early_ns, batch.early_ns);
    assert_eq!(result.restart, batch.restart);
    assert_eq!(result.exact, batch.exact);
}

/// Outputs of a batch are shown one after the other, and none in the past.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn display_times_keep_their_order() {
    let mut display = any_display();
    let batch = any_batch();
    let (arrival, now) = (any_time(), any_time());
    kani::assume(arrival <= now);
    let finished = kani::any::<bool>().then(any_time);
    kani::assume(finished.is_none_or(|at| at <= now));
    let last = display.slot.filter(|_| !batch.restart);
    let ready = Ready {
        arrival,
        now,
        finished,
        fifo: kani::any(),
    };
    let times = display.times(ready, &batch);
    assert!(display.seen < WINDOW << display.calm && display.calm <= CALM);
    assert!(display.rest <= RECUR);
    let i: usize = kani::any();
    kani::assume(i < batch.outputs());
    assert!(times[i] >= now);
    assert!(i == 0 || times[i] >= times[i - 1]);
    assert!(last.is_none_or(|last| times[0] >= last));
    assert!(display.slot == Some(times[batch.outputs() - 1]));
}

/// Any average of intervals up to a pause. `source` restarts after any other
/// interval, so the real average is one.
fn any_mean(grid: &Grid, _: usize) -> Option<u64> {
    if grid.count < 2 {
        return None;
    }
    let mean = any_up_to(PAUSE);
    kani::assume(mean > 0);
    Some(mean)
}

fn any_grid(target: f64, exact: bool) -> Grid {
    let count = any_up_to(4 * (LONG as u64 + 1) - 1) as usize;
    let mut grid = Grid {
        count,
        last: any_between(-SLOWEST, SLOWEST / 8),
        locked: kani::any(),
        steady: any_up_to(1 << 40) as usize,
        target,
        carry: any_between(-(PAUSE as i64) / 2, PAUSE as i64 / 2),
        wait_ns: kani::any(),
        exact,
        whole: kani::any(),
        met: any_up_to(1 << 40) as usize,
        ..Grid::default()
    };
    if count > 0 {
        grid.arrivals[(count - 1) % (LONG + 1)] = any_time();
    }
    grid
}

/// Whatever the source does, a batch fits into the images that exist, its
/// samples lie in order between the two frames, and none is lost on the way.
fn any_source(whole: bool, exact: bool) {
    let target = 1.0 + any_up_to(999) as f64;
    let multiplier = 1 + any_up_to(4) as usize;
    let capacity = 1 + any_up_to(MAX as u64 - 1) as usize;
    let limits = Limits {
        target,
        multiplier,
        capacity,
        whole,
        exact,
    };
    let mut grid = any_grid(target, exact);
    let batch = if whole && exact {
        grid.capped_source(any_time(), &limits)
    } else {
        let divisor = multiplier - usize::from(multiplier > 2 && kani::any());
        grid.with_cap(any_time(), kani::any(), &limits, divisor)
    };
    assert!(batch.samples.len() <= capacity);
    assert!(batch.step_ns > 0 && batch.step_ns <= 1_000_000_000);
    assert!(batch.span_ns > 0);
    assert!((-SLOWEST..=SLOWEST / 8).contains(&grid.last));
    assert!(grid.count > 0 && grid.count < 4 * (LONG + 1));
}

macro_rules! sources {
    ($($name:ident $whole:literal $exact:literal)*) => {$(
        #[kani::proof]
        #[kani::unwind(8)]
        #[kani::solver(kissat)]
        #[kani::stub(Grid::mean, any_mean)]
        #[kani::stub(planned, every)]
        #[kani::stub(part, any_part)]
        #[kani::stub(steps, any_steps)]
        #[kani::stub(shortest, any_shortest)]
        #[kani::stub(Grid::spacing, any_spacing)]
        fn $name() {
            any_source($whole, $exact);
        }
    )*};
}

sources! {
    a_batch_of_whole_sources_fits true false
    a_batch_of_capped_starts_fits true true
    a_batch_on_the_grid_fits false false
    a_batch_of_exact_times_fits false true
}

/// Up to 1000 outputs per second.
fn any_shortest(_: &Limits) -> u64 {
    any_step(1_000_000)
}
/// A locked step is up to one percent shorter than the target's, by the test
/// in `spacing`. The range is all that a batch needs from the choice.
fn any_spacing(_: &mut Grid, _: u64, _: &Limits) -> (u64, bool) {
    (any_step(990_000), kani::any())
}
fn any_step(least: u64) -> u64 {
    let step = any_up_to(SLOWEST as u64);
    kani::assume(step >= least);
    step
}

/// What a division means, which is easier to solve than one. Counts that no
/// batch can hold are not told apart.
fn any_steps(room: i64, step: i64) -> i64 {
    const MANY: i64 = MAX as i64 + 2;
    assert!(room <= 1 << 31 && step >= 990_000);
    let whole: i64 = kani::any();
    if room < 0 {
        kani::assume((-(1 << 31)..=0).contains(&whole));
        return whole;
    }
    kani::assume((0..2200).contains(&whole));
    let mut end = 0;
    for n in 0..MANY {
        if n == whole {
            kani::assume(end <= room && room < end + step);
            return whole;
        }
        end += step;
    }
    kani::assume(room >= end);
    whole
}

static LAST: AtomicI64 = AtomicI64::new(0);

/// Samples have to increase between 0 and 1. The quotients do, also rounded to
/// 24 bits, when their numerators are a millionth of the span apart.
fn any_part(at: i64, span: i64) -> f32 {
    let least = (span / 1_000_000).max(1);
    let last = LAST.swap(at, Relaxed);
    assert!(at >= last + least && at <= span - least);
    let quotient = kani::any();
    kani::assume(quotient > 0.0 && quotient < 1.0);
    quotient
}

/// Refused samples would be outputs that nobody shows.
fn every(samples: &[f32]) -> Plan {
    // `any_part` has checked their order.
    Plan::fixed(samples.len()).unwrap()
}
