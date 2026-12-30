// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_rate, any_up_to};

#[kani::proof]
#[kani::solver(kissat)]
fn a_cap_is_never_above_the_user_or_the_display() {
    let hz = any_rate(20.0, 1000.0);
    let known = kani::any::<bool>().then_some(hz);
    let mut cap = AutoCap {
        presents: any_up_to(1 << 60),
        refresh: known,
        applied: kani::any(),
        target_user: kani::any(),
    };
    let user = any_up_to(1000) as u32;
    let per_source = any_up_to(5) as usize;
    kani::assume(per_source > 0);
    let target = kani::any::<bool>().then(|| any_rate(1.0, 1000.0));
    let output = Output { per_source, target };
    let eligible = kani::any();
    let got = cap.step(user, output, eligible, || known);
    assert!(got.fps.is_finite() && got.fps >= 0.0);
    assert!(user == 0 || got.fps <= f64::from(user));
    assert!(got.automatic || got.fps == f64::from(user));
    assert!(!got.automatic || eligible && got.fps > 0.0);
    if let (true, Some(hz)) = (got.automatic, known) {
        assert!(got.fps <= hz);
    }
}

#[kani::proof]
#[kani::solver(kissat)]
fn a_refresh_is_known_and_plausible_or_none() {
    for hz in [from_period_ns(kani::any()), from_millihertz(kani::any())] {
        assert!(hz.is_none_or(|hz| (20.0..=1000.0).contains(&hz)));
    }
    let mode = from_mode(
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
    );
    assert!(mode.is_finite() && mode >= 0.0);
}
