// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::{
    proofs::{any_rate, any_time, any_up_to},
    source::proofs::any_clock,
};

/// The interval that is learned is one that was seen, up to a pause.
#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn a_cadence_is_an_interval_between_frames() {
    let mut cadence = Cadence {
        at: kani::any::<bool>().then(|| any_time().ns()),
        intervals: kani::any(),
        count: any_up_to(7) as usize,
        period: any_up_to(PAUSE),
        slower: kani::any::<bool>().then(|| any_up_to(PAUSE)),
    };
    for interval in cadence.intervals {
        kani::assume((1..=PAUSE).contains(&interval));
    }
    cadence.observe(any_time().ns());
    assert!(cadence.count < WINDOW && cadence.period <= PAUSE);
    assert!(cadence.slower.is_none_or(|p| p <= PAUSE));
}

fn increasing(batch: &OutputBatch, count: usize) {
    let (mut before, mut n) = (None, 0);
    for at in batch.targets() {
        assert!(before.is_none_or(|b| at > b));
        before = Some(at);
        n += 1;
    }
    assert!(n == count && before == Some(batch.last()));
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn outputs_of_a_spread_batch_follow_each_other() {
    let mut pacer = Pacer::default();
    pacer.cadence.period = any_up_to(PAUSE);
    let (now, count) = (any_time().ns(), kani::any());
    if let Some(batch) = pacer.spread(now, any_up_to(1_000_000_000), count) {
        assert!(batch.first == now);
        increasing(&batch, count);
    }
}

/// Also across batches, whenever they are ready and also after a change of
/// the rate.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn outputs_of_capped_batches_follow_each_other() {
    let hz = any_rate(1.0, 1000.0);
    let before = kani::any::<bool>().then(|| any_time().ns());
    let mut pacer = Pacer {
        clock: any_clock(),
        cadence: Cadence::default(),
        tail: before.map(|at| Tail {
            hz: if kani::any() {
                hz
            } else {
                any_rate(1.0, 1000.0)
            },
            at,
        }),
    };
    let (ready, count) = (any_time().ns(), kani::any());
    if let Some(batch) = pacer.capped(ready, any_time().ns(), hz, count) {
        assert!(batch.first >= ready && before.is_none_or(|b| batch.first > b));
        increasing(&batch, count);
        assert!(pacer.tail.is_some_and(|t| t.at == batch.last()));
    }
}
