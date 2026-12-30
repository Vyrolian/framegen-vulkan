// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::lateness::Lateness;

#[test]
fn a_shorter_window_tracks_each_kind_and_zero_disables_correction() {
    for samples in 0..=32 {
        let mut calls = Lateness::with_history(samples);
        for n in 0..99i64 {
            calls.left(true, (200 + 2 * n) as u64);
            for _ in 0..3 {
                calls.left(false, 100);
            }
            let count = (n + 1).min(i64::from(samples));
            let expected = if count == 0 {
                0
            } else {
                100 + 2 * n + 1 - count
            };
            assert_eq!(calls.difference(), expected);
        }
    }
}

#[test]
fn it_compares_the_last_four_of_each_kind() {
    let mut lateness = Lateness::default();
    lateness.left(true, 170);
    assert_eq!(lateness.difference(), 0);
    lateness.left(false, 140);
    assert_eq!(lateness.difference(), 30);
    // One that is more than twice as late as usual does not count.
    lateness.left(true, 170);
    lateness.left(true, 5000);
    assert_eq!(lateness.difference(), 30);
    for _ in 0..4 {
        lateness.left(true, 100);
    }
    assert_eq!(lateness.difference(), -40);
    for late in [140, 140, u64::MAX] {
        lateness.left(false, late);
    }
    assert_eq!(lateness.difference(), -40);
}

#[test]
fn outputs_right_at_their_slots_do_not_differ() {
    let mut lateness = Lateness::default();
    for real in [true, false, true, false] {
        lateness.left(real, 0);
        assert_eq!(lateness.difference(), 0);
    }
}
