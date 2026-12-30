// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

// The decisions have to be safe whatever the measurements say, so these are
// any numbers at all.
fn any_mean(_: &mut [u64; WINDOW], _: u8) -> f64 {
    kani::any()
}
fn any_required(_: f64, _: f64, _: u8) -> Option<usize> {
    kani::any::<bool>().then(any_multiplier)
}
fn any_threshold(_: f64, _: usize, _: usize, _: f64, _: u8) -> f64 {
    kani::any()
}

fn any_multiplier() -> usize {
    LEAST + any_up_to((MOST - LEAST) as u64) as usize
}

impl Lowest {
    /// Just after the search has opened a trial, before the next sample.
    pub(crate) fn at_trial(target: f64, multiplier: usize) -> Self {
        Self {
            multiplier,
            target,
            previous: Some(Time::ZERO),
            phase: Phase::Probe,
            ..Self::default()
        }
    }
}

fn pending(phase: Phase) -> Option<Raise> {
    match phase {
        Phase::Check(raise) | Phase::Settle(Some(raise)) => Some(raise),
        _ => None,
    }
}

fn fine(l: &Lowest) -> bool {
    (LEAST..=MOST).contains(&l.multiplier)
        && l.count < WINDOW
        && (LEAST..=l.multiplier).contains(&l.cap_multiplier())
        && (PATIENCE..=LONGEST).contains(&l.refusal)
        && pending(l.phase)
            .is_none_or(|r| (LEAST..=MOST).contains(&r.from) && (1..=PROOF).contains(&r.windows))
}

/// From any history the multiplier stays one that the models can make.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::unwind(7)]
#[kani::stub(usual, any_mean)]
#[kani::stub(required, any_required)]
#[kani::stub(required_fps, any_threshold)]
fn the_multiplier_stays_between_two_and_five() {
    let raise = Raise {
        from: any_multiplier(),
        minimum_fps: kani::any(),
        windows: any_up_to(PROOF.into()) as u8,
        failed: kani::any(),
    };
    let mut lowest = Lowest {
        multiplier: any_multiplier(),
        target: any_up_to(1000) as f64,
        previous: kani::any::<bool>().then(any_time),
        intervals: [1; WINDOW],
        count: any_up_to(WINDOW as u64 - 1) as usize,
        phase: match any_up_to(3) {
            0 => Phase::Settle(kani::any::<bool>().then_some(raise)),
            1 => Phase::Track(kani::any()),
            2 => Phase::Probe,
            _ => Phase::Check(raise),
        },
        since: any_time(),
        refused: any_time(),
        refusal: any_up_to(LONGEST),
    };
    kani::assume(fine(&lowest));
    let before = lowest.multiplier;
    let from = pending(lowest.phase).map(|r| r.from);
    let old_target = lowest.target;
    let target = 1.0 + any_up_to(999) as f64;
    let user = any_up_to(1000) as u32;
    let got = lowest.source_capped(any_time(), target, user);
    assert!(fine(&lowest) && got == lowest.multiplier);
    // Only lowering the target or reverting a failed raise can jump down.
    let minimum = whole_divisor(target, user).unwrap_or(MOST).max(LEAST);
    assert!(lowest.cap_multiplier() >= minimum);
    assert!(
        got >= before - 1 || from.is_some_and(|m| m.max(minimum) == got) || target < old_target
    );
}
