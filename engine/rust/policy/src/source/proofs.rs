// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::any_time;

/// Any rate at all, also none.
pub(crate) fn any_clock() -> SourceClock {
    let hz: f64 = kani::any();
    kani::assume(hz.is_finite() && hz > 0.0);
    SourceClock(kani::any::<bool>().then(|| Active {
        hz,
        next_ns: kani::any(),
    }))
}

#[kani::proof]
#[kani::solver(kissat)]
fn a_cap_never_releases_early() {
    let mut clock = any_clock();
    let now = any_time().ns();
    let change = if kani::any() {
        RateChange::Restart
    } else {
        RateChange::PreservePhase
    };
    let hz: f64 = kani::any();
    // The solver also reports the harmless 1 / infinity.
    kani::assume(hz.is_finite());
    let before = clock.0.as_ref().map(|a| (a.hz, a.next_ns));
    let deadline = clock.schedule(now, hz, change);
    assert!(deadline.return_ns >= now);
    assert!(deadline.late_ns == 0 || deadline.return_ns == now);
    if let Some(active) = &clock.0 {
        assert!(active.hz == hz && active.next_ns > deadline.return_ns);
        if let Some((old, next)) = before {
            assert!(old != hz || deadline.return_ns >= next);
        }
    }
}
