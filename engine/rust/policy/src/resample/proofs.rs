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
        min_step_ns: any_up_to(step_ns),
        recover_on_source: kani::any(),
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
        rules: Rules::default(),
        source_hold: 0,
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

/// Independent binary32 encodings of the interior points of 1 through 5
/// equal parts. Start with arbitrary valid samples, including off-grid ones.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn even_samples_are_the_correct_fractions() {
    let values: [f32; MAX] = kani::any();
    let count = any_up_to(MAX as u64) as usize;
    let Ok(samples) = Plan::explicit(&values[..count]) else {
        return;
    };
    let before = Batch {
        samples,
        real: kani::any(),
        exact: true,
        ..Batch::default()
    };
    let after = before.ending_on_real(Spacing::Even);
    let expected: &[u32] = match before.outputs() {
        0 | 1 => &[],
        2 => &[0x3f000000],
        3 => &[0x3eaaaaab, 0x3f2aaaab],
        4 => &[0x3e800000, 0x3f000000, 0x3f400000],
        5 => &[0x3e4ccccd, 0x3ecccccd, 0x3f19999a, 0x3f4ccccd],
        _ => unreachable!(),
    };
    assert_eq!(after.real, before.outputs() != 0);
    assert_eq!(after.samples.len(), expected.len());
    for (sample, bits) in after.samples.samples().iter().zip(expected) {
        assert_eq!(sample.to_bits(), *bits);
    }
}

/// Run the clock twice with an arbitrary prior slot, before a recovery
/// window can close. The equality of inputs also holds during recovery.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn redistributing_samples_preserves_every_deadline() {
    let values: [f32; MAX] = kani::any();
    let count = any_up_to(MAX as u64) as usize;
    let Ok(samples) = Plan::explicit(&values[..count]) else {
        return;
    };
    let batch = Batch {
        samples,
        exact: true,
        ..any_batch()
    };
    let mut before = Display {
        slot: kani::any::<bool>().then(any_time),
        ..Display::default()
    };
    let mut after = Display { ..before };
    let now = any_time();
    let ready = Ready {
        arrival: any_time().min(now),
        now,
        finished: kani::any::<bool>().then(any_time).map(|t| t.min(now)),
        fifo: kani::any(),
    };
    let even = batch.ending_on_real(Spacing::Even);
    // Display::times reads only the length and timing fields. Keep this
    // check independent of the display history and the actual deadlines.
    assert_eq!(even.outputs(), batch.outputs());
    assert_eq!(even.step_ns, batch.step_ns);
    assert_eq!(even.min_step_ns, batch.min_step_ns);
    assert_eq!(even.recover_on_source, batch.recover_on_source);
    assert_eq!(even.span_ns, batch.span_ns);
    assert_eq!(even.early_ns, batch.early_ns);
    assert_eq!(even.restart, batch.restart);
    assert_eq!(even.exact, batch.exact);
    let original = before.times(ready, &batch);
    let changed = after.times(ready, &even);
    assert_eq!(original, changed);
    assert_eq!(before.slot, after.slot);
    assert_eq!(before.excess, after.excess);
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

/// Induction step for a clock whose upper bound advances by one step per
/// output. If readiness and the previous slot fit, all the new slots fit.
/// Spare time below that bound can only increase within the batch.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn bounded_readiness_cannot_stack_slot_delay() {
    let mut display = any_display();
    let mut batch = any_batch();
    batch.step_ns = any_between(1, SLOWEST) as u64;
    let (arrival, now) = (any_time(), any_time());
    kani::assume(arrival <= now);
    let ready = Ready {
        arrival,
        now,
        finished: kani::any::<bool>().then(any_time).map(|t| t.min(now)),
        fifo: kani::any(),
    };
    let before = display.slot;
    let times = display.times(ready, &batch);
    if batch.outputs() == 0 {
        assert!(display.slot.is_none() || display.slot == before);
        return;
    }
    let first = before.map_or(now, |at| now.max(at + batch.step_ns));
    assert!(times[0] <= first);
    let i = any_up_to((batch.outputs() - 1) as u64) as usize;
    assert!(i == 0 || times[i] <= times[i - 1] + batch.step_ns);
    assert_eq!(display.slot, Some(times[batch.outputs() - 1]));
}

/// A later image ready within its own bound can spend at most that slot's
/// spare time. The previous proof gives the final slot at least as much.
#[kani::proof]
fn tail_misses_fit_the_remaining_time() {
    let (slot, ready, bound) = (any_time(), any_time(), any_time());
    kani::assume(slot <= bound && ready <= bound);
    let mut tail = Tail {
        late: any_time().ns(),
        spare: kani::any::<bool>().then(|| any_time().ns()),
    };
    let old = tail.late;
    tail.observe(slot, ready);
    assert!(tail.late <= old.max(bound.since(slot)));
}

/// Complete the induction even when a pending late image is confirmed.
/// A departure within half a step does not rebase the clock. Larger ones
/// must themselves meet the bound, since the clock then follows them.
#[kani::proof]
#[kani::solver(kissat)]
fn bounded_departures_and_tails_preserve_the_slot_bound() {
    let mut display = any_display();
    let (slot, sent, bound) = (any_time(), any_time(), any_time());
    let step = any_between(1, SLOWEST) as u64;
    kani::assume(slot <= bound);
    kani::assume(sent <= bound || sent.since(slot) <= step / 2);
    display.slot = Some(slot);
    let tail = Tail {
        late: any_up_to(bound.since(slot)),
        spare: kani::any::<bool>().then(|| any_time().ns()),
    };
    display.sent_with_tail(sent, step, tail);
    assert!(display.slot.unwrap() <= bound);
    display.catch_up();
    assert!(display.slot.unwrap() <= bound);
    assert!(display.pending.is_none());
}

/// Between measurement windows, an early batch with a recovery budget
/// must spend its recovery budget within the configured rate bound,
/// provided the worker is ready that far ahead.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn a_ready_batch_spends_the_recovery_budget() {
    let mut display = any_display();
    let slot = any_time();
    display.slot = Some(slot);
    kani::assume(display.seen + 1 < WINDOW << display.calm);
    let mut batch = any_batch();
    batch.restart = false;
    kani::assume(batch.outputs() > 0);
    let planned = slot + batch.step_ns;
    let cut = display
        .excess
        .min(batch.step_ns / 32)
        .min(batch.step_ns - batch.min_step_ns);
    let now = any_time();
    kani::assume(now <= planned - cut);
    let ready = Ready {
        arrival: now,
        now,
        finished: None,
        fifo: kani::any(),
    };
    let times = display.times(ready, &batch);
    if batch.recover_on_source && ready.fifo {
        assert_eq!(times[0], planned);
        let held = display.take_source_hold();
        assert!(
            held >= cut && held <= (batch.step_ns - batch.min_step_ns) * batch.outputs() as u64
        );
        assert_eq!(display.take_source_hold(), 0);
    } else {
        assert!(times[0] <= planned - cut);
    }
    assert!(times[0] >= planned - (batch.step_ns - batch.min_step_ns));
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
        source_hold: kani::any(),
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
        grid.present(any_time(), kani::any(), &limits)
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

/// Neither old intervals nor admission waits may lengthen the step when
/// the current source fits in the available images.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::unwind(6)]
#[kani::stub(Grid::mean, any_mean)]
fn whole_sources_with_capacity_keep_the_target_step() {
    let capacity = 1 + any_up_to(MAX as u64 - 1) as usize;
    let divisor = 1 + any_up_to(capacity as u64) as usize;
    let step = any_step(1_000_000);
    let limits = Limits {
        target: 1e9 / step as f64,
        multiplier: divisor,
        capacity,
        whole: true,
        exact: false,
    };
    let elapsed = any_up_to(PAUSE);
    kani::assume(elapsed > 0 && elapsed <= step * (capacity as u64 + 1));
    let mut grid = any_grid(limits.target, false);
    let batch = grid.whole(elapsed, step, &limits, kani::any(), divisor);
    assert_eq!(batch.step_ns, step);
    assert!(batch.real && batch.outputs() <= capacity + 1);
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
