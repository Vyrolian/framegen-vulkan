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
fn any_measured(_: f64, _: f64, _: usize) -> (f64, f64) {
    kani::any()
}
fn any_verdict(_: &Raise, _: usize, _: f64, _: f64, _: u8) -> bool {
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
            settling: false,
            probing: true,
            ..Self::default()
        }
    }
}

fn fine(l: &Lowest) -> bool {
    (LEAST..=MOST).contains(&l.multiplier)
        && l.count < WINDOW
        && (LEAST..=l.multiplier).contains(&l.cap_multiplier())
        && (PATIENCE..=LONGEST).contains(&l.refusal)
        && l.raise
            .as_ref()
            .is_none_or(|r| (LEAST..=MOST).contains(&r.from) && (1..=PROOF).contains(&r.windows))
}

/// From any history the multiplier stays one that the models can make.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::unwind(7)]
#[kani::stub(usual, any_mean)]
#[kani::stub(measured, any_measured)]
#[kani::stub(Raise::disappoints, any_verdict)]
fn the_multiplier_stays_between_two_and_five() {
    let mut lowest = Lowest {
        multiplier: any_multiplier(),
        target: any_up_to(1000) as f64,
        previous: kani::any::<bool>().then(any_time),
        intervals: [1; WINDOW],
        count: any_up_to(WINDOW as u64 - 1) as usize,
        settling: kani::any(),
        since: any_time(),
        probing: kani::any(),
        raise: kani::any::<bool>().then(|| Raise {
            from: any_multiplier(),
            rate: any_up_to(1 << 32) as f64,
            windows: any_up_to(PROOF.into()) as u8,
            failed: kani::any(),
        }),
        short: kani::any(),
        refused: any_time(),
        refusal: any_up_to(LONGEST),
    };
    kani::assume(fine(&lowest));
    let before = lowest.multiplier;
    let from = lowest.raise.as_ref().map(|r| r.from);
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
