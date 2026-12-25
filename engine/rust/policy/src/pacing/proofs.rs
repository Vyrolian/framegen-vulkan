// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::{
    proofs::{any_rate, any_time},
    source::proofs::any_clock,
};

fn increasing(batch: &OutputBatch, count: usize) {
    let (mut before, mut n) = (None, 0);
    for at in batch.targets() {
        assert!(before.is_none_or(|b| at > b));
        before = Some(at);
        n += 1;
    }
    assert!(n == count && before == Some(batch.last()));
}

/// Across batches, whenever they are ready and also after a change of the
/// rate.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn outputs_of_capped_batches_follow_each_other() {
    let hz = any_rate(1.0, 1000.0);
    let before = kani::any::<bool>().then(|| any_time().ns());
    let mut pacer = Pacer {
        clock: any_clock(),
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
