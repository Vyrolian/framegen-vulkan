// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::{any_time, any_up_to};

fn any_steady() -> Steady {
    let steady = Steady {
        at: kani::any::<bool>().then(any_time),
        gaps: kani::any(),
        count: any_up_to(1 << 32) as usize,
    };
    for gap in &steady.gaps[..steady.count.min(MEMORY)] {
        kani::assume((1..=PAUSE).contains(gap));
    }
    steady
}

/// Whatever the times are, only gaps up to a pause count.
#[kani::proof]
#[kani::unwind(6)]
fn only_gaps_between_frames_count() {
    let mut steady = any_steady();
    let (before, at) = (steady.at, any_time());
    let count = steady.count;
    steady.finished(at);
    for gap in &steady.gaps[..steady.count.min(MEMORY)] {
        assert!((1..=PAUSE).contains(gap));
    }
    assert!(steady.at == Some(at));
    assert!(steady.count == 0 || steady.count == count || steady.count == count + 1);
    assert!(before.is_some() || steady.count == count);
}

/// The usual gap lies between the shortest and the longest that count.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn the_usual_gap_is_like_those_seen() {
    let steady = any_steady();
    let gaps = &steady.gaps[..steady.count.min(MEMORY)];
    let (mut least, mut most) = (u64::MAX, 0);
    for &gap in gaps {
        (least, most) = (least.min(gap), most.max(gap));
    }
    match steady.usual() {
        Some(usual) => assert!(least <= usual && usual <= most),
        None => assert!(gaps.is_empty()),
    }
}
