// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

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
