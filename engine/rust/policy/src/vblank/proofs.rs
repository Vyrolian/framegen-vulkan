// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_between, any_up_to, LATEST};

/// Any refresh within decades. `rounding` shows what the real
/// divisions give.
fn any_refresh(_: &Grid, _: u64) -> i64 {
    any_between(-(1 << 38), 1 << 38)
}

/// Outputs of a batch never change places, and a floor holds for the first.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::stub(Grid::first_from, any_refresh)]
#[kani::stub(Grid::nearest, any_refresh)]
fn outputs_keep_their_order() {
    let grid = Grid {
        at_ns: 1 << 60,
        period_ns: 4_167_395,
    };
    let mut plan = Refreshes {
        last_ns: kani::any::<bool>().then(kani::any),
    };
    let outputs = any_up_to(5) as usize;
    kani::assume(outputs > 0);
    let floor = kani::any::<bool>().then(kani::any);
    let shown = plan.assign(grid, kani::any(), any_up_to(1_000_000_000), outputs, floor);
    assert!(shown.spread >= 0 && shown.outputs == outputs as i64);
    let i = kani::any();
    kani::assume(i < outputs);
    assert!(shown.refresh(i) <= shown.last);
    assert!(shown.refresh(outputs - 1) == shown.last);
    assert!(i == 0 || shown.refresh(i - 1) <= shown.refresh(i));
}

/// The refreshes next to a time, up to four seconds from the observed one.
fn rounding(period_ns: u64) {
    let grid = Grid {
        at_ns: any_up_to(LATEST),
        period_ns,
    };
    let ns = any_up_to(LATEST);
    kani::assume(ns.abs_diff(grid.at_ns) < 1 << 32);
    let (at, period) = (ns as i64, period_ns as i64);
    let first = grid.time(grid.first_from(ns));
    assert!(first >= at && first - at < period);
    let near = grid.time(grid.nearest(ns));
    assert!((near - at).abs() <= period / 2 + 1);
}

macro_rules! rounds {
    ($($name:ident $period:literal)*) => {$(
        #[kani::proof]
        #[kani::solver(kissat)]
        fn $name() {
            rounding($period);
        }
    )*};
}

rounds! {
    refreshes_at_60_hz 16_666_667
    refreshes_at_144_hz 6_944_444
    refreshes_at_240_hz 4_167_395
    refreshes_at_360_hz 2_777_778
}
