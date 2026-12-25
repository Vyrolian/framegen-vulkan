// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::{pacing::Pacer, source::RateChange};

const MS: u64 = 1_000_000;

#[test]
fn capped_outputs_stay_within_one_slot_of_the_cap() {
    let mut p = Pacer::default();
    let _ = p.cap(0, 50., RateChange::Restart);
    assert!(p.capped(30 * MS, 20 * MS, 100., 2).is_none());
    let late = p.capped(30 * MS - 1, 20 * MS, 100., 2).unwrap();
    assert!(late.targets().eq([30 * MS - 1, 40 * MS - 1]));
    // The next batch continues one slot after the last output.
    let next = p.capped(31 * MS, 40 * MS, 100., 2).unwrap();
    assert!(next.targets().eq([50 * MS - 1, 60 * MS - 1]));
    // Outputs that are spread leave no tail to continue.
    p.reset_outputs();
    let free = p.capped(61 * MS, 80 * MS, 100., 2).unwrap();
    assert!(free.targets().eq([70 * MS, 80 * MS]));
}

#[test]
fn invalid_counts_or_extreme_timestamps_never_wrap() {
    let mut p = Pacer::default();
    let _ = p.cap(160 * MS, 50., RateChange::Restart);
    for count in [0, 1, 6, usize::MAX] {
        assert!(p.capped(160 * MS, 180 * MS, 100., count).is_none());
    }
    assert!(p.capped(u64::MAX, u64::MAX, 100., 2).is_none());
}
