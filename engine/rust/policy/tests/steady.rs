// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::{steady::Steady, Time};

const MS: u64 = 1_000_000;

fn at(ms: u64) -> Time {
    Time::from_ns(ms * MS)
}

#[test]
fn gpu_intervals_recover_without_worker_observations_or_arrival_estimates() {
    let mut steady = Steady::default();
    // At half a nanosecond per tick the counter wraps after the first gap.
    let start = u64::MAX - 68 * MS;
    for ms in [0, 32, 64, 96, 128, 136, 144, 152, 160] {
        steady.first_tick(start.wrapping_add(ms * 2 * MS), 0.5, None);
        if ms == 128 {
            assert_eq!(steady.usual(), Some(32 * MS));
        }
    }
    assert_eq!(steady.usual(), Some(8 * MS));
    for outputs in 2..=5 {
        assert_eq!(steady.step(0, outputs), Some(8 * MS / outputs as u64));
        assert_eq!(
            steady.step(15 * MS, outputs),
            Some(15 * MS / outputs as u64)
        );
    }
}

#[test]
fn consecutive_gpu_timestamps_take_priority_over_worker_wakes() {
    let mut s = Steady::with_history(1);
    s.first_tick(0, 1., Some(at(100)));
    s.first_tick(9 * MS, 1., Some(at(110)));
    assert_eq!(s.usual(), Some(9 * MS));
    s.first_tick(21 * MS, 1., None);
    assert_eq!(s.usual(), Some(12 * MS));
    s.first_tick(32 * MS, 1., Some(at(132)));
    assert_eq!(s.usual(), Some(11 * MS));
    s.first_tick(41 * MS, 1., Some(at(140)));
    assert_eq!(s.usual(), Some(9 * MS));
}

#[test]
fn a_missing_query_uses_host_pairs_until_the_next_device_pair() {
    let mut s = Steady::with_history(1);
    s.first_tick(0, 1., Some(at(100)));
    s.first_tick(9 * MS, 1., Some(at(110)));
    s.first_finished(at(123));
    assert_eq!(s.usual(), Some(13 * MS));
    s.first_tick(27 * MS, 1., Some(at(134)));
    assert_eq!(s.usual(), Some(11 * MS));
    s.first_tick(36 * MS, 1., Some(at(144)));
    assert_eq!(s.usual(), Some(9 * MS));
}

#[test]
fn gpu_intervals_never_span_a_host_observation_timeout_or_pause() {
    let mut s = Steady::with_history(1);
    s.first_tick(0, 1., None);
    s.first_tick(9 * MS, 1., None);
    s.observe_first(4, at(10), Some(at(11)), None);
    s.first_tick(20 * MS, 1., None);
    assert_eq!(s.usual(), Some(9 * MS));
    s.interrupt();
    s.first_tick(35 * MS, 1., None);
    assert_eq!(s.usual(), Some(9 * MS));
    s.first_tick(46 * MS, 1., None);
    assert_eq!(s.usual(), Some(11 * MS));
    s.first_tick(297 * MS, 1., None);
    assert_eq!(s.usual(), None);
    s.first_tick(310 * MS, 1., None);
    assert_eq!(s.usual(), Some(13 * MS));
    s.first_tick(310 * MS, 1., None);
    assert_eq!(s.usual(), None);
}

/// The usual gap after each of these, in milliseconds.
fn after(gaps: &[u64]) -> Vec<Option<u64>> {
    let (mut steady, mut now) = (Steady::default(), 1000);
    steady.finished(at(now));
    assert_eq!(steady.usual(), None);
    let mut next = |gap: &u64| {
        now += gap;
        steady.finished(at(now));
        steady.usual().map(|gap| gap / MS)
    };
    gaps.iter().map(&mut next).collect()
}

#[test]
fn profile_windows_keep_only_recent_intervals_through_wraps_and_resets() {
    for size in 1..=32 {
        let mut steady = Steady::with_history(size);
        for _ in 0..2 {
            let mut now = 1000;
            steady.finished(at(now));
            assert_eq!(steady.usual(), None);
            for i in 0..99u64 {
                now += 20 + i;
                steady.finished(at(now));
                let n = (i + 1).min(u64::from(size));
                assert_eq!(steady.usual(), Some((40 + 2 * i + 1 - n) * MS / 2));
            }
            steady.reset();
        }
    }
}

#[test]
fn off_preserves_only_the_cap_and_one_follows_the_last_interval() {
    for size in [0, 1, 32] {
        let mut s = Steady::with_history(size);
        for at_ms in [0, 12, 36] {
            s.finished(at(at_ms));
        }
        let expected = match size {
            0 => None,
            1 => Some(24 * MS),
            _ => Some(18 * MS),
        };
        assert_eq!(s.usual(), expected);
        assert_eq!(s.step(0, 2), expected.map(|n| n / 2));
        assert_eq!(s.step(30 * MS, 2), Some(15 * MS));
        for n in 0..4 {
            s.observe_first(4, at(40 + n * 8), None, None);
            assert_eq!(s.usual(), expected);
        }
        s.observe_first(4, at(72), None, None);
        assert_eq!(s.usual(), (size != 0).then_some(8 * MS));
    }
}

#[test]
fn a_full_window_still_rejects_outliers_and_sums_in_64_bits() {
    let mut s = Steady::with_history(32);
    let mut now = 0;
    s.finished(at(now));
    for _ in 0..32 {
        now += 250;
        s.finished(at(now));
    }
    assert_eq!(s.usual(), Some(250 * MS));
    for _ in 0..17 {
        now += 10;
        s.finished(at(now));
    }
    assert_eq!(s.usual(), Some(10 * MS));
}

#[test]
fn it_is_the_mean_of_the_last_four() {
    let usual = after(&[10, 12, 8, 10, 14, 16, 12, 14]);
    assert_eq!(usual, [10, 11, 10, 10, 11, 12, 13, 14].map(Some));
}

#[test]
fn a_hitch_does_not_count() {
    assert_eq!(after(&[10, 10, 10, 40, 10, 10, 10]), [Some(10); 7]);
    // Two of them are half of what counts, so they are a new pace.
    assert_eq!(after(&[10, 10, 40, 40]).last(), Some(&Some(25)));
}

#[test]
fn a_pause_forgets_it() {
    assert_eq!(
        after(&[10, 250, 251, 20, 0]),
        [Some(10), Some(130), None, Some(20), None]
    );
}

#[test]
fn an_interruption_leaves_out_one_gap() {
    let mut steady = Steady::default();
    for ms in [1000, 1010] {
        steady.finished(at(ms));
    }
    steady.interrupt();
    steady.finished(at(1200));
    assert_eq!(steady.usual(), Some(10 * MS));
    steady.finished(at(1220));
    assert_eq!(steady.usual(), Some(15 * MS));
}

#[test]
fn outputs_share_the_usual_gap_or_the_interval_of_the_cap() {
    let mut steady = Steady::default();
    assert_eq!(steady.step(0, 2), None);
    assert_eq!(steady.step(12 * MS, 2), Some(6 * MS));
    steady.finished(at(1000));
    steady.finished(at(1024));
    assert_eq!(steady.step(12 * MS, 2), Some(12 * MS));
    assert_eq!(steady.step(30 * MS, 5), Some(6 * MS));
    // Shorter steps than a millisecond are not worth a wait.
    let mut fast = Steady::default();
    fast.finished(at(1000));
    fast.finished(at(1003));
    assert_eq!((fast.step(0, 3), fast.step(0, 4)), (Some(MS), None));
}
