// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::{
    lowest::{Lowest, LOOSE, MOST, STRICT},
    Time,
};

const SECOND: f64 = 1e9;

/// A game that could run at `speed(seconds)` behind a cap of target /
/// multiplier. Returns the multiplier at every source.
fn play(speed: impl Fn(f64) -> f64, target: f64, seconds: f64) -> Vec<(f64, usize)> {
    let mut lowest = Lowest::default();
    let (mut now, mut seen) = (SECOND, Vec::new());
    while now < (1.0 + seconds) * SECOND {
        let at = now / SECOND - 1.0;
        let multiplier = lowest.source(Time::from_ns(now as u64), target, STRICT);
        seen.push((at, multiplier));
        now += SECOND / speed(at).min(target / multiplier as f64);
    }
    seen
}

fn share(seen: &[(f64, usize)], after: f64, multiplier: usize) -> f64 {
    let tail: Vec<_> = seen.iter().filter(|s| s.0 >= after).collect();
    tail.iter().filter(|s| s.1 == multiplier).count() as f64 / tail.len() as f64
}

#[test]
fn a_fast_game_never_leaves_the_least_multiplier() {
    for speed in [60.0, 75.0, 200.0] {
        assert_eq!(share(&play(|_| speed, 120.0, 60.0), 0.0, 2), 1.0);
    }
}

#[test]
fn a_slow_game_gets_the_first_multiplier_that_reaches_the_target() {
    for (speed, target, least) in [
        (59.9, 120.0, 2),
        (45.0, 120.0, 3),
        (31.0, 120.0, 4),
        (30.0, 144.0, 5),
        (72.0, 165.0, 3),
        (15.0, 240.0, MOST),
    ] {
        let seen = play(|_| speed, target, 300.0);
        // Within a second, and again after every try of a lower one.
        assert_eq!(
            seen.iter().find(|s| s.0 >= 2.5).unwrap().1,
            least,
            "{speed}"
        );
        assert!(share(&seen, 2.5, least) > 0.94, "{speed}");
        assert!(seen.iter().all(|s| s.1 <= least), "{speed}");
    }
}

#[test]
fn failed_tries_become_rare() {
    let seen = play(|_| 45.0, 120.0, 600.0);
    let tries = |from: f64, to: f64| {
        seen.windows(2)
            .filter(|w| w[0].1 > w[1].1 && (from..to).contains(&w[1].0))
            .count()
    };
    assert!(tries(0.0, 60.0) >= 2);
    assert!(tries(300.0, 600.0) <= 4);
}

#[test]
fn a_game_that_becomes_faster_gets_a_lower_multiplier() {
    let seen = play(|at| if at < 4.0 { 31.0 } else { 90.0 }, 120.0, 40.0);
    assert_eq!(seen.iter().find(|s| s.0 > 3.0).unwrap().1, 4);
    assert_eq!(share(&seen, 25.0, 2), 1.0);
}

#[test]
fn hitches_and_pauses_do_not_raise_it() {
    let mut frame = 0;
    let mut lowest = Lowest::default();
    let mut now = SECOND as u64;
    for _ in 0..4000 {
        frame += 1;
        now += match frame {
            f if f % 400 == 0 => 3_000_000_000,
            f if f % 40 == 0 => 120_000_000,
            _ => 16_700_000,
        };
        assert_eq!(lowest.source(Time::from_ns(now), 120.0, STRICT), 2);
    }
}

/// Every output delays a game that waits for the frame it just presented.
#[test]
fn a_game_that_only_slows_down_keeps_the_least_multiplier() {
    let mut lowest = Lowest::default();
    let (mut now, mut interval) = (SECOND, 28e6);
    let mut seen = Vec::new();
    while now < 301.0 * SECOND {
        let multiplier = lowest.source(Time::from_ns(now as u64), 120.0, STRICT);
        seen.push((now / SECOND - 1.0, multiplier));
        // It takes a while to settle at the new speed.
        interval += (14e6 * multiplier as f64 - interval) / 8.0;
        now += interval;
    }
    assert!(share(&seen, 0.0, 2) > 0.9);
    assert!(share(&seen, 150.0, 2) > 0.95);
}

/// Measured with a client that waits for its previous frame.
#[test]
fn a_raise_has_time_to_settle() {
    let mut lowest = Lowest::default();
    let (mut now, mut interval, mut raised) = (SECOND, 13.5e6, None);
    for _ in 0..250 {
        let multiplier = lowest.source(Time::from_ns(now as u64), 165.0, STRICT);
        if multiplier == 3 && raised.is_none() {
            raised = Some(now);
            interval = 23e6;
        }
        let settled = if multiplier == 2 { 13.5e6 } else { 18.2e6 };
        interval += (settled - interval) / 16.0;
        now += interval;
        assert_eq!(multiplier, if raised.is_some() { 3 } else { 2 });
    }
    assert!(raised.unwrap() < 2.0 * SECOND);
}

/// Pacing comes first: a source that cannot hold a cap gets the next one. A
/// loose target only waits until that is certain.
#[test]
fn a_loose_target_holds_a_cap_that_it_almost_meets() {
    for (name, demand, fps, usual) in [
        ("strict", STRICT, 74.0, 4),
        ("loose", LOOSE, 74.0, 4),
        ("loose", LOOSE, 78.0, 3),
    ] {
        let mut lowest = Lowest::default();
        let (mut now, mut seen) = (SECOND, Vec::new());
        while now < 121.0 * SECOND {
            let multiplier = lowest.source(Time::from_ns(now as u64), 240.0, demand);
            seen.push((now / SECOND - 1.0, multiplier));
            now += SECOND / f64::min(fps, 240.0 / multiplier as f64);
        }
        let part = share(&seen, 6.0, usual);
        assert!(part > 0.8, "{name} {fps}: {part}");
    }
}

/// Loading in an open world: up to a second at 30 FPS.
#[test]
fn a_hitch_does_not_raise_a_loose_target() {
    let mut lowest = Lowest::default();
    let mut now = SECOND;
    while now < 61.0 * SECOND {
        assert_eq!(lowest.source(Time::from_ns(now as u64), 120.0, LOOSE), 2);
        let hitch = now % (7.0 * SECOND) < SECOND;
        now += SECOND / if hitch { 30.0 } else { 60.0 };
    }
}
