// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

/// An extended cutoff leaves room for any observed handoff inside the
/// resampler's step/8 window. It adds at most one sixty-fourth of a step.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::unwind(10)]
fn marker_allowance_fits_the_sampling_window() {
    let step = any_up_to(50_000_000);
    kani::assume(step >= 1_000_000);
    let delay = MarkerDelay {
        step,
        tuning: crate::tuning::Tuning {
            early_wake: kani::any(),
            late_grace: kani::any(),
            history: kani::any(),
            ..Default::default()
        },
        recent: kani::any(),
        next: 0,
        marker: any_time(),
    };
    let last = any_time();
    let Adjustment { extra, lead } = delay.adjustment(step, Some(last));
    assert!(lead <= (step / 16).saturating_sub(delay.marker.since(last)));
    for &sample in &delay.recent[..delay.history()] {
        assert!(lead <= sample);
    }
    assert!(extra <= step / 64);
    if extra > 0 {
        for &sample in &delay.recent[..delay.history()] {
            assert!(sample >= 2 * extra && sample <= step / 16);
            assert!(step / 16 + extra + sample <= step / 8);
        }
    }
}

/// For any deadline returned by the slot chooser, short waits stay
/// unchanged and longer ones retain at least half a step.
#[kani::proof]
#[kani::solver(kissat)]
fn marker_lead_only_shortens_long_holds() {
    let step = any_up_to(50_000_000);
    kani::assume(step >= 1_000_000);
    let now = any_time();
    let at = now + any_up_to(MOST);
    let adjustment = Adjustment {
        extra: 0,
        lead: any_up_to(step / 16),
    };
    let wake = adjustment.release(now, at, step);
    assert!(now <= wake && wake <= at);
    assert!(at.since(wake) <= adjustment.lead);
    assert!(wake == at || wake >= now + step / 2);
}

/// A stall can only move future starts. The new origin is within this draw,
/// and removes exactly the increase in the simulation-to-present span.
#[kani::proof]
#[kani::solver(kissat)]
fn fifo_moves_only_an_unissued_start() {
    let start = any_time();
    let present = any_time();
    let prior = any_up_to(MOST);
    let pace = Pace {
        origin: start,
        step_ns: 1 + any_up_to(50_000_000),
        least: 1 + any_up_to(4),
    };
    let last = any_time();
    let mut beat = Beat {
        pace: Some(Rhythm::Grid(pace)),
        last: Some(last),
        fifo_age: Some(prior),
    };
    let result = beat.follow_fifo(pace, start, present);
    let period = pace.step_ns * pace.least;
    assert_eq!(
        result.is_some(),
        last <= start && present.since(start) >= prior + period
    );
    if let Some(origin) = result {
        assert!(start + period <= origin && origin <= present);
        assert_eq!(present.since(origin), prior);
        assert_eq!(beat.last, Some(origin));
    } else {
        assert_eq!(beat.last, Some(last));
    }
}

#[kani::proof]
#[kani::solver(kissat)]
fn a_separate_source_period_holds_only_for_the_remaining_time() {
    let period = any_up_to(MOST);
    kani::assume(period > 0);
    let last = any_time();
    let now = any_time();
    kani::assume(last <= now);
    let mut beat = Beat::default();
    beat.follow_source(period);
    assert_eq!(beat.start(last), last);
    assert_eq!(beat.start(now), now.max(last + period));
}

/// A frame never starts before it may, waits at most `MOST`, and starts on a
/// beat unless nothing in reach is one.
#[kani::proof]
#[kani::solver(kissat)]
fn a_start_is_on_the_beat() {
    let step_ns = any_up_to(50_000_000);
    kani::assume(step_ns >= 1_000_000);
    let pace = Pace {
        origin: any_time(),
        step_ns,
        least: any_up_to(5),
    };
    let now = any_time();
    // The clock never goes back, so the last start lies this far ahead at most.
    let last = kani::any::<bool>().then(any_time);
    kani::assume(last.is_none_or(|last| last <= now + MOST));
    let mut beat = Beat {
        pace: Some(Rhythm::Grid(pace)),
        last,
        fifo_age: None,
    };
    let at = beat.start(now);
    assert!(at >= now && at <= now + MOST);
    let Some(on) = beat.last else {
        assert!(at == now);
        return;
    };
    assert!(at == on.max(now) && on >= now - step_ns / 16);
    if let Some(last) = last {
        assert!(on.since(last) >= pace.least.max(1) * step_ns - step_ns / 2);
    }
}
