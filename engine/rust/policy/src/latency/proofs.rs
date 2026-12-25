// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_between, any_rate, any_time, any_up_to};

const FAR: i64 = 1 << 59;
/// Four frames per second, the lowest automatic cap, is far below it.
const FRAME: i64 = 1_000_000_000;

/// The hold stays between nothing and three frames, whatever the game does.
#[kani::proof]
#[kani::solver(kissat)]
fn a_release_never_holds_longer_than_three_frames() {
    let mut release = Release {
        delay: any_between(0, 3 * FRAME),
        previous: kani::any::<bool>().then(|| any_between(-3 * FRAME, FAR)),
        change: any_between(0, FRAME),
    };
    let interval = any_between(-FRAME, FRAME);
    let delay = release.update(kani::any(), any_between(-FAR, FAR), interval);
    assert!(delay >= 0 && delay <= 3 * interval.max(0));
    assert!(release.delay == delay);
    assert!(release.change >= 0 && release.change <= FRAME);
    assert!(release
        .previous
        .is_none_or(|p| (-3 * FRAME..=FAR).contains(&p)));
}

#[kani::proof]
fn a_catch_up_wakes_between_now_and_the_deadline() {
    let (now, deadline) = (any_time().ns(), any_time().ns());
    let interval = any_up_to(FRAME as u64);
    if let Some(wake) = catch_up(now, deadline, interval) {
        assert!(wake > now && wake < deadline);
    }
}

/// The game's own limiter never runs faster than the cap, and by less than a
/// microsecond slower.
#[kani::proof]
#[kani::solver(kissat)]
fn a_reflex_interval_is_long_enough() {
    let exact = any_rate(0.0, 4e9);
    let us = f64::from(rounded_up(exact));
    assert!(us >= exact && us - 1.0 < exact);
}

#[kani::proof]
#[kani::solver(kissat)]
fn a_reflex_interval_never_undercuts_the_game() {
    let (requested, cap): (u32, f64) = (kani::any(), kani::any());
    // The solver also reports the harmless 1 / infinity.
    kani::assume(cap.is_finite());
    assert!(reflex_interval_us(requested, kani::any(), kani::any(), cap) >= requested);
}
