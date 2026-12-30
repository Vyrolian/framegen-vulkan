// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::proofs::any_time;

#[kani::proof]
fn only_admission_after_the_slot_can_correct_the_grid() {
    let source = Source {
        at: any_time(),
        admitted: any_time(),
        waited_for: kani::any::<bool>().then(any_time),
        ..Source::default()
    };
    let blocked = source.admitted.since(source.at);
    let late = source
        .waited_for
        .map_or(0, |slot| source.admitted.since(slot));
    assert_eq!(source.overdue(), blocked.min(late));
}
