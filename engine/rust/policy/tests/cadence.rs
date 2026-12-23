// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::{pacing::Pacer, source::RateChange};

const MS: u64 = 1_000_000;

fn train() -> Pacer {
    let mut p = Pacer::default();
    for n in 0..=8 {
        assert_eq!(p.learned_period_ns(), None);
        p.observe(n * 20 * MS, true);
    }
    assert_eq!(p.learned_period_ns(), Some(20 * MS));
    p
}

#[test]
fn a_slower_rate_needs_two_blocks_and_a_pause_forgets_it() {
    let mut p = train();
    let mut now = 160 * MS;
    for (period, expected) in [(33, 20), (30, 30), (16, 16)] {
        for _ in 0..8 {
            now += period * MS;
            p.observe(now, true);
        }
        assert_eq!(p.learned_period_ns(), Some(expected * MS));
    }
    now += 250 * MS + 1;
    p.observe(now, true);
    assert_eq!(p.learned_period_ns(), None);
    assert!(p.spread(now, 0, 2).is_none());
    let batch = p.spread(now, 20 * MS, 2).unwrap();
    assert!(batch.targets().eq([now, now + 10 * MS]));
}

#[test]
fn bursts_count_with_their_full_mean() {
    let mut p = Pacer::default();
    let mut now = 0;
    p.observe(now, true);
    for delta in [10, 10, 10, 10, 10, 10, 10, 90] {
        now += delta * MS;
        p.observe(now, true);
    }
    assert_eq!(p.learned_period_ns(), Some(20 * MS));
}

#[test]
fn an_inactive_source_forgets_its_cadence() {
    let mut p = train();
    p.observe(180 * MS, false);
    assert_eq!(p.learned_period_ns(), None);
    // The next active source has no interval yet.
    for n in 0..8 {
        p.observe((200 + n * 10) * MS, true);
        assert_eq!(p.learned_period_ns(), None);
    }
    p.observe(280 * MS, true);
    assert_eq!(p.learned_period_ns(), Some(10 * MS));
}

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
    // Spread outputs do not leave a tail to continue.
    let _ = p.spread(60 * MS, 20 * MS, 2).unwrap();
    let free = p.capped(61 * MS, 80 * MS, 100., 2).unwrap();
    assert!(free.targets().eq([70 * MS, 80 * MS]));
}

#[test]
fn invalid_counts_or_extreme_timestamps_never_wrap() {
    let mut p = train();
    let _ = p.cap(160 * MS, 50., RateChange::Restart);
    for count in [0, 1, 6, usize::MAX] {
        assert!(p.spread(160 * MS, 20 * MS, count).is_none());
        assert!(p.capped(160 * MS, 180 * MS, 100., count).is_none());
    }
    assert!(p.spread(u64::MAX, 20 * MS, 2).is_none());
    assert!(p.spread(0, u64::MAX, 2).is_none());
    assert!(p.capped(u64::MAX, u64::MAX, 100., 2).is_none());
}
