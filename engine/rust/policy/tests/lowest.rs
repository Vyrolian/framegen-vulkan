// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::{
    lowest::{whole_divisor, Lowest, MOST},
    refresh::{AutoCap, Output},
    resample::{Grid, Limits},
    source::SourceClock,
    tuning::{Rule, Rules},
    Time,
};

const SECOND: f64 = 1e9;

/// A game that could run at `speed(seconds)` behind a cap of target /
/// multiplier. Returns the multiplier at every source.
fn play(speed: impl Fn(f64) -> f64, target: f64, seconds: f64) -> Vec<(f64, usize)> {
    let mut lowest = Lowest::default();
    let (mut now, mut seen) = (SECOND, Vec::new());
    let mut spare = 0;
    while now < (1.0 + seconds) * SECOND {
        let at = now / SECOND - 1.0;
        let multiplier = lowest.measured(
            Time::from_ns(now as u64),
            target,
            0,
            Some(spare),
            &Rules::DEFAULT,
        );
        seen.push((at, multiplier));
        let work = SECOND / speed(at);
        let elapsed = work.max(SECOND * multiplier as f64 / target);
        spare = (elapsed - work) as u64;
        now += elapsed;
    }
    seen
}

#[test]
fn a_manual_limit_cannot_trigger_impossible_rates_or_free_frames() {
    for (target, user) in [
        (120., 45),
        (170., 74),
        (170., 75),
        (170., 76),
        (170., 77),
        (170., 80),
    ] {
        let mut lowest = Lowest::default();
        let mut cap = AutoCap::default();
        let mut clock = SourceClock::default();
        let mut now = 0;
        let mut last = 0;
        while now < 80_000_000_000 {
            let m = lowest.source_capped(Time::from_ns(now), target, user);
            let output = Output {
                per_source: lowest.get(),
                target: Some(target),
            };
            let c = cap.step(user, output, true, || None);
            let release = clock.schedule(now, c.fps, c.change).return_ns;
            if now > 3_000_000_000 {
                assert_eq!((m, output.per_source), (3, 3), "{target}/{user}");
            }
            if last > 0 {
                assert!(release - last >= (SECOND / f64::from(user)) as u64 - 1);
            }
            last = release;
            now = release + 2_000_000;
        }
    }
}

fn share(seen: &[(f64, usize)], after: f64, multiplier: usize) -> f64 {
    let tail: Vec<_> = seen.iter().filter(|s| s.0 >= after).collect();
    tail.iter().filter(|s| s.1 == multiplier).count() as f64 / tail.len() as f64
}

#[test]
fn steady_spacing_keeps_the_requested_output_rate_and_complies_with_the_cap() {
    for (target, user, m) in [
        (170., 80, 3),
        (170., 82, 3),
        (170., 83, 3),
        (170., 85, 2),
        (144., 72, 2),
        (165., 60, 3),
        (170., 42, 5),
    ] {
        assert_eq!(whole_divisor(target, user), Some(m));
        let mut lowest = Lowest::default();
        let mut grid = Grid::default();
        let mut cap = AutoCap::default();
        let mut t = Time::ZERO;
        let mut total = 0;
        for i in 0..1001 {
            let divisor = lowest.source_capped(t, target, user);
            assert_eq!(divisor, m);
            assert_eq!(lowest.get(), m);
            let fps = cap
                .step(
                    user,
                    Output {
                        per_source: divisor,
                        target: Some(target),
                    },
                    true,
                    || None,
                )
                .fps;
            assert!(fps <= f64::from(user));
            let batch = grid.source(
                t,
                &Limits {
                    target,
                    multiplier: m,
                    whole: true,
                    exact: false,
                    capacity: 4,
                },
            );
            if i > 0 {
                assert!(batch.real);
                assert_eq!(batch.outputs(), m);
                total += batch.outputs();
            }
            if i < 1000 {
                t = t + (SECOND / fps) as u64;
            }
        }
        assert!((total as f64 * SECOND / t.ns() as f64 - target).abs() < 0.001);
    }
    assert_eq!(whole_divisor(1e9 / 6_944_444.0, 72), Some(2));
    assert_eq!(whole_divisor(170., 33), None);
    assert_eq!(whole_divisor(170., 0), Some(1));
}

#[test]
fn steady_spacing_learns_the_load_and_recovers_without_a_manual_limit() {
    for speed in [80.0_f64, 82.0, 83.0] {
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        let mut spare = 0;
        for frame in 0..2000 {
            let m = lowest.measured(now, 170., 0, Some(spare), &Rules::DEFAULT);
            if (200..1000).contains(&frame) {
                assert_eq!(m, 3);
            }
            if frame >= 1400 {
                assert_eq!(m, 2);
            }
            let speed = if frame < 1000 { speed } else { 130. };
            let elapsed = SECOND / speed.min(170. / m as f64);
            spare = (elapsed - SECOND / speed) as u64;
            now = now + elapsed as u64;
        }
    }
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
        // Five complete groups that fall short confirm the change.
        let raised = 5.0 * 16.0 / speed;
        assert_eq!(
            seen.iter().find(|s| s.0 >= raised).unwrap().1,
            least,
            "{speed}"
        );
        assert!(share(&seen, raised, least) > 0.94, "{speed}");
        assert!(seen.iter().all(|s| s.1 <= least), "{speed}");
    }
}

#[test]
fn a_steady_load_never_triggers_a_faster_cap() {
    let seen = play(|_| 45.0, 120.0, 600.0);
    assert_eq!(seen.windows(2).filter(|w| w[0].1 != w[1].1).count(), 1);
    assert_eq!(share(&seen, 3.0, 3), 1.0);
}

#[test]
fn incomplete_measurements_can_still_prove_a_faster_cap() {
    let mut lowest = Lowest::default();
    let mut now = Time::ZERO;
    let mut spare = None;
    for i in 0..800 {
        let m = lowest.measured(now, 170., 0, spare, &Rules::DEFAULT);
        if (120..400).contains(&i) {
            assert_eq!(m, 5);
        }
        if i >= 640 {
            assert_eq!(m, 2);
        }
        let work = if i < 400 { 28_571_429 } else { 7_692_308 };
        let elapsed = work.max(1_000_000_000 * m as u64 / 170);
        // Alternate windows can only certify 3×, others already fit 2×.
        spare = (i % 5 != 0).then_some(elapsed - work);
        now = now + elapsed;
    }
}

#[test]
fn any_coverage_recovers_when_every_observation_shows_the_load_drop() {
    for known in 0..=16 {
        for offset in 0..16 {
            let mut lowest = Lowest::default();
            let mut now = Time::ZERO;
            let mut spare = Some(0);
            for frame in 0..1100 {
                let m = lowest.measured(now, 170., 0, spare, &Rules::DEFAULT);
                if (120..400).contains(&frame) {
                    assert_eq!(m, 5);
                }
                if frame >= 720 {
                    assert_eq!(m, 2, "{known}/16, offset {offset}, frame {frame}");
                }
                let work = if frame < 400 { 28_571_429 } else { 7_692_308 };
                let elapsed = work.max(1_000_000_000 * m as u64 / 170);
                spare = (frame < 400 || (frame + offset) % 16 < known).then_some(elapsed - work);
                now = now + elapsed;
            }
        }
    }
}

#[test]
fn confirmed_zero_spare_time_never_triggers_a_faster_cap() {
    let mut lowest = Lowest::default();
    let mut now = Time::ZERO;
    for i in 0..12_000 {
        let m = lowest.source(now, 170.);
        if i >= 100 {
            assert_eq!(m, 3);
        }
        now = now + 12_500_000.max(1_000_000_000 * m as u64 / 170);
    }
}

#[test]
fn recovery_after_a_long_heavy_scene_follows_the_workload() {
    for switch in 100..400 {
        let at = switch as f64;
        let seen = play(|t| if t < at { 35.0 } else { 130.0 }, 170.0, at + 7.0);
        assert_eq!(seen.iter().find(|s| s.0 >= at).unwrap().1, 5);
        // Even a switch inside a group needs at most one more full
        // group. At 34 real FPS two groups take less than a second.
        assert_eq!(share(&seen, at + 1.0, 2), 1.0, "switch at {at}");
    }
}

#[test]
fn sixteen_good_frames_prove_recovery_at_every_group_offset() {
    for offset in 0..16 {
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        for i in 0..=80 + offset {
            let m = lowest.source(now, 170.);
            assert_eq!(m, if i < 80 { 2 } else { 5 });
            now = now + 29_411_765;
        }
        for i in 1..=16 {
            let m = lowest.measured(now, 170., 0, Some(21_000_000), &Rules::DEFAULT);
            assert_eq!(m, if i < 16 { 5 } else { 2 }, "offset {offset}");
            now = now + 29_411_765;
        }
    }
}

#[test]
fn a_fully_measured_group_can_recover_directly_to_any_sustainable_cap() {
    for (user, work, expected) in [
        (0, 7_692_308, 2),
        (0, 12_500_000, 3),
        (0, 18_000_000, 4),
        (82, 7_692_308, 3),
        (42, 7_692_308, 5),
    ] {
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        for _ in 0..=160 {
            lowest.source_capped(now, 170., user);
            now = now + 29_411_765;
        }
        assert_eq!(lowest.get(), 5);
        for frame in 1..=16 {
            let m = lowest.measured(now, 170., user, Some(29_411_765 - work), &Rules::DEFAULT);
            assert_eq!(m, if frame < 16 { 5 } else { expected });
            now = now + 29_411_765;
        }
    }
}

#[test]
fn early_recovery_accepts_the_slowest_frame_but_a_confirmed_average_still_wins() {
    for (groups, expected) in [(5, 3), (1, 2)] {
        let mut rules = Rules::DEFAULT;
        rules.set(Rule::Confirm, groups);
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        for _ in 0..=160 {
            lowest.measured(now, 170., 0, Some(0), &rules);
            now = now + 29_411_765;
        }
        assert_eq!(lowest.get(), 5);
        // The mean fits 85 FPS, but the slowest frame fits only 56.7.
        for frame in 1..=16 {
            let work = if frame == 8 { 16_000_000 } else { 8_000_000 };
            lowest.measured(now, 170., 0, Some(29_411_765 - work), &rules);
            now = now + 29_411_765;
        }
        assert_eq!(lowest.get(), expected);
    }
}

#[test]
fn a_fast_average_with_a_doubtful_frame_keeps_normal_confirmation() {
    // At 170 FPS a 2× source has 11.765 ms. Even 11.7 ms misses
    // the faster cap's early margin. Missing and busy samples also veto it.
    for doubtful in [None, Some(0), Some(17_647_059 - 11_700_000)] {
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        for _ in 0..=160 {
            lowest.source(now, 170.);
            now = now + 17_647_059;
        }
        for frame in 1..=80 {
            let spare = if frame % 16 == 1 {
                doubtful
            } else {
                Some(17_647_059 - 7_692_308)
            };
            let m = lowest.measured(now, 170., 0, spare, &Rules::DEFAULT);
            assert_eq!(
                m,
                if frame < 80 { 3 } else { 2 },
                "frame {frame}, {doubtful:?}"
            );
            now = now + 17_647_059;
        }
    }
}

#[test]
fn small_cap_errors_preserve_a_fast_source_and_a_lower_target_takes_effect_now() {
    for speed in [85.0, 84.5] {
        assert_eq!(share(&play(|_| speed, 170.0, 60.0), 0.0, 2), 1.0);
    }
    let mut lowest = Lowest::default();
    for i in 0..140 {
        lowest.source(Time::from_ns(i * 29_000_000), 170.0);
    }
    assert_eq!(lowest.get(), 5);
    assert_eq!(lowest.source(Time::from_ns(140 * 29_000_000), 60.0), 2);
}

#[test]
fn a_confirmed_load_at_the_boundary_can_recover_after_a_heavy_scene() {
    for hz in [120., 144., 170., 240., 360.] {
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        let period = (3e9_f64 / hz).round() as u64;
        for _ in 0..=96 {
            lowest.source(now, hz);
            now = now + period;
        }
        assert_eq!(lowest.get(), 3);
        let spare = period - (2e9_f64 / hz).round() as u64;
        for i in 1..=80 {
            let got = lowest.measured(now, hz, 0, Some(spare), &Rules::DEFAULT);
            assert_eq!(got, if i < 80 { 3 } else { 2 }, "{hz}, {i}");
            now = now + period;
        }
    }
}

#[test]
fn crossing_the_cap_does_not_toggle_the_divisor() {
    for run in [1, 16, 48, 80, 120] {
        let mut lowest = Lowest::default();
        let mut now = Time::ZERO;
        for i in 0..2000 {
            let work = if i / run % 2 == 0 {
                11_904_762
            } else {
                11_627_907
            };
            let gap = work.max(11_764_705);
            now = now + gap;
            let got = lowest.measured(now, 170., 0, Some(gap - work), &Rules::DEFAULT);
            assert_eq!(got, 2, "84/86 FPS, run {run}, frame {i}");
        }
    }
}

#[test]
fn a_game_that_becomes_faster_gets_a_lower_multiplier() {
    let seen = play(|at| if at < 8.0 { 31.0 } else { 90.0 }, 120.0, 40.0);
    assert_eq!(seen.iter().find(|s| s.0 > 7.0).unwrap().1, 4);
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
        assert_eq!(lowest.source(Time::from_ns(now), 120.0), 2);
    }
}

/// Every output delays a game that waits for the frame it just presented.
#[test]
fn a_game_that_only_slows_down_keeps_the_least_multiplier() {
    let mut lowest = Lowest::default();
    let (mut now, mut interval) = (SECOND, 28e6);
    let mut seen = Vec::new();
    while now < 301.0 * SECOND {
        let multiplier = lowest.source(Time::from_ns(now as u64), 120.0);
        seen.push((now / SECOND - 1.0, multiplier));
        // It takes a while to settle at the new speed.
        interval += (14e6 * multiplier as f64 - interval) / 8.0;
        now += interval;
    }
    assert!(share(&seen, 0.0, 2) > 0.9);
    assert!(share(&seen, 150.0, 2) > 0.95);
    assert_eq!(seen.windows(2).filter(|w| w[0].1 != w[1].1).count(), 2);
}

/// Measured with a client that waits for its previous frame.
#[test]
fn a_raise_has_time_to_settle() {
    let mut lowest = Lowest::default();
    let (mut now, mut interval, mut raised) = (SECOND, 13.5e6, None);
    for _ in 0..250 {
        let multiplier = lowest.source(Time::from_ns(now as u64), 165.0);
        if multiplier == 3 && raised.is_none() {
            raised = Some(now);
            interval = 23e6;
        }
        let settled = if multiplier == 2 { 13.5e6 } else { 18.2e6 };
        interval += (settled - interval) / 16.0;
        now += interval;
        assert_eq!(multiplier, if raised.is_some() { 3 } else { 2 });
    }
    assert!(raised.unwrap() < 2.5 * SECOND);
}

/// Pacing comes first: a source that cannot hold a cap gets the next one, but
/// only once that is certain.
#[test]
fn a_cap_that_is_almost_met_holds() {
    for (fps, usual) in [(74.0, 4), (78.0, 4), (79.5, 3)] {
        let mut lowest = Lowest::default();
        let (mut now, mut seen) = (SECOND, Vec::new());
        while now < 121.0 * SECOND {
            let multiplier = lowest.source(Time::from_ns(now as u64), 240.0);
            seen.push((now / SECOND - 1.0, multiplier));
            now += SECOND / f64::min(fps, 240.0 / multiplier as f64);
        }
        let part = share(&seen, 6.0, usual);
        assert!(part > 0.8, "{fps}: {part}");
    }
}

/// Loading in an open world: up to a second at 30 FPS.
#[test]
fn a_long_hitch_does_not_raise_it() {
    let mut lowest = Lowest::default();
    let mut now = SECOND;
    while now < 61.0 * SECOND {
        assert_eq!(lowest.source(Time::from_ns(now as u64), 120.0), 2);
        let hitch = now % (7.0 * SECOND) < SECOND;
        now += SECOND / if hitch { 30.0 } else { 60.0 };
    }
}
