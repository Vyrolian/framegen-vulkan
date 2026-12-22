// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::{
    beat::Beat,
    resample::{Grid, Limits},
};

const STEP: u64 = 10_000_000;

fn limits() -> Limits {
    Limits {
        target: 100.0,
        multiplier: 5,
        capacity: 4,
        whole: true,
        exact: true,
    }
}

/// The most frames that can start on beats 1 to `last`, when frame `i` keeps
/// the game busy for `costs[i]` twelfths of a beat. Tries every schedule.
fn most(costs: &[u64], beat: u64, last: u64) -> usize {
    let Some((cost, rest)) = costs.split_first() else {
        return 0;
    };
    let first = beat + cost.div_ceil(12).max(1);
    (first..=last)
        .map(|next| 1 + most(rest, next, last))
        .max()
        .unwrap_or(0)
}

/// Every order of five costs from a third of a beat to more than three.
#[test]
fn no_schedule_on_the_beat_starts_more_frames() {
    const COSTS: [u64; 8] = [4, 11, 12, 13, 23, 25, 31, 40];
    for code in 0..8usize.pow(5) {
        let costs: [u64; 5] = std::array::from_fn(|i| COSTS[code / 8usize.pow(i as u32) % 8]);
        let mut beat = Beat::default();
        beat.follow(7 * STEP + 3, STEP, 1);
        let origin = beat.start(50 * STEP + 3);
        let (mut now, mut starts) = (origin, vec![]);
        for cost in costs {
            now = beat.start(now + cost * STEP / 12);
            assert_eq!((now - origin) % STEP, 0, "{costs:?}");
            starts.push((now - origin) / STEP);
        }
        for last in 1..=12 {
            let started = starts.iter().filter(|&&s| s <= last).count();
            assert_eq!(
                started,
                most(&costs, 0, last),
                "{costs:?} {starts:?} to {last}"
            );
        }
    }
}

/// Uneven work from 1.2 to 4.4 beats. Every beat gets one output, every real
/// frame is shown, and each output shows exactly its own time.
#[test]
fn frames_on_the_beat_have_no_motion_error() {
    let (mut beat, mut grid) = (Beat::default(), Grid::default());
    beat.follow(1_000_000_000, STEP, 1);
    let mut now = beat.start(1_000_000_000);
    assert!(grid.source(now, &limits()).restart);
    let (mut shown, mut seed) = (now, 1u64);
    for i in 0..5000 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let work = STEP * 12 / 10 + (seed >> 33) % (STEP * 32 / 10);
        // The thread wakes up to 0.1 ms late.
        let start = beat.start(now + work) + (seed >> 40) % 100_000;
        let batch = grid.source(start, &limits());
        assert!(batch.real && !batch.restart, "{i}");
        for sample in batch.samples.samples() {
            shown += STEP;
            let at = now + ((start - now) as f64 * f64::from(*sample)) as u64;
            assert!(at.abs_diff(shown) < 100, "{i}: {at} {shown}");
        }
        shown += STEP;
        // A wake up to a sixteenth late still counts as on the beat.
        assert!(
            start.abs_diff(shown) <= STEP / 16 + 100_000,
            "{i}: {start} {shown}"
        );
        let at = grid.beat().unwrap();
        assert_eq!(at, shown);
        beat.follow(at, STEP, 1);
        now = start;
    }
}

/// A frame that slipped is not shown off the beat, and the next one is back.
#[test]
fn a_slipped_frame_is_replaced_at_the_exact_time() {
    let (mut beat, mut grid) = (Beat::default(), Grid::default());
    beat.follow(0, STEP, 1);
    let mut now = beat.start(100 * STEP);
    grid.source(now, &limits());
    let mut real = 0;
    for i in 0..300 {
        let slip = if i % 10 == 9 { STEP * 4 / 10 } else { 0 };
        now = beat.start(now + STEP * 17 / 10) + slip;
        let batch = grid.source(now, &limits());
        assert_eq!(batch.real, slip == 0, "{i}");
        real += usize::from(batch.real);
        assert_eq!(grid.beat().unwrap() % STEP, 0);
        beat.follow(grid.beat().unwrap(), STEP, 1);
    }
    assert_eq!(real, 270);
}

#[test]
fn a_lower_cap_and_a_stop_are_followed() {
    let mut beat = Beat::default();
    assert_eq!(beat.start(5), 5);
    beat.follow(0, STEP, 3);
    let first = beat.start(10 * STEP - 5);
    assert_eq!(first, 10 * STEP);
    // Shortly after a beat still counts as on it.
    assert_eq!(beat.start(first + STEP), first + 3 * STEP);
    assert_eq!(beat.start(first + 6 * STEP + 1000), first + 6 * STEP + 1000);
    assert_eq!(beat.start(first + 9 * STEP), first + 9 * STEP);
    beat.stop();
    assert_eq!(beat.start(12345), 12345);
}
