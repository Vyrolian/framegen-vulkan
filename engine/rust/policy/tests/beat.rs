// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
use fgvk_policy::{
    beat::{source_period, supports_cap, Beat, MarkerDelay, Pace},
    resample::{Grid, Limits, Spacing},
    Time,
};

const STEP: u64 = 10_000_000;

fn at(ns: u64) -> Time {
    Time::from_ns(ns)
}

fn pace(origin: u64, least: u64) -> Pace {
    Pace {
        origin: at(origin),
        step_ns: STEP,
        least,
    }
}

fn limits() -> Limits {
    Limits {
        target: 100.0,
        multiplier: 5,
        capacity: 4,
        whole: true,
        exact: true,
    }
}

#[test]
fn strict_wakes_and_partial_handoff_compensation_are_independent() {
    use fgvk_policy::tuning::{Rule, Tuning};
    let mut tuning = Tuning {
        history: 1,
        ..Tuning::DEFAULT
    };
    tuning.rules.set(Rule::Cutoff, 0);
    tuning.rules.set(Rule::LeadGain, 5);
    let mut delay = MarkerDelay::default();
    delay.configure(tuning);
    delay.follow(STEP);
    delay.observe(at(STEP), at(STEP + 200_000));
    let mut beat = Beat::default();
    beat.follow(pace(STEP, 1));
    assert_eq!(beat.start_with_markers(at(STEP), &delay), at(STEP));
    assert_eq!(
        beat.start_with_markers(at(2 * STEP + 1), &delay),
        at(3 * STEP - 100_000)
    );
}

#[test]
fn profiles_control_marker_history_lead_and_grace_independently() {
    use fgvk_policy::tuning::Tuning;
    for history in 1..=8 {
        for early_wake in [false, true] {
            for late_grace in [false, true] {
                let mut m = MarkerDelay::default();
                m.configure(Tuning {
                    history,
                    early_wake,
                    late_grace,
                    ..Tuning::DEFAULT
                });
                m.follow(STEP);
                let mut beat = Beat::default();
                beat.follow(pace(STEP, 1));
                assert_eq!(beat.start(at(STEP)), at(STEP));
                let late = at(2 * STEP + STEP / 16 + 1);
                for _ in 0..history {
                    let mut trial = beat;
                    assert_eq!(trial.start_with_markers(late, &m), at(3 * STEP));
                    let release = at(STEP);
                    m.observe(release, release + 200_000);
                }
                let mut trial = beat;
                assert_eq!(
                    trial.start_with_markers(late, &m),
                    if late_grace {
                        late
                    } else {
                        at(3 * STEP) - if early_wake { 200_000 } else { 0 }
                    }
                );
                let missed = at(2 * STEP + STEP / 4);
                assert_eq!(
                    beat.start_with_markers(missed, &m),
                    at(3 * STEP) - if early_wake { 200_000 } else { 0 }
                );
            }
        }
    }
}

#[test]
fn a_near_miss_uses_the_current_slot_and_preserves_the_next_one() {
    // Cyberpunk, 160 FPS. The simulation marker arrived 141–261 us
    // after release over the preceding eight frames.
    let step = 6_250_000;
    let origin = at(1_000_000_000);
    let mut delay = MarkerDelay::default();
    delay.follow(step);
    for ns in [
        142_594, 244_721, 141_006, 260_857, 243_847, 160_692, 230_577, 236_643,
    ] {
        delay.observe(origin, origin + ns);
    }
    let mut beat = Beat::default();
    beat.follow(Pace {
        origin,
        step_ns: step,
        least: 1,
    });
    assert_eq!(beat.start_with_markers(origin, &delay), origin);
    let ready = origin + step + step / 16 + 8_618;
    let mut ordinary = beat;
    assert_eq!(ordinary.start(ready).since(ready), 5_850_757);
    assert_eq!(beat.start_with_markers(ready, &delay), ready);
    let marker = ready + 199_043;
    delay.observe(ready, marker);
    let mut grid = Grid::default();
    let limits = Limits {
        target: 160.0,
        ..limits()
    };
    grid.source(origin, &limits);
    let batch = grid.source(marker, &limits);
    assert!(batch.real && batch.outputs() == 1);
    assert_eq!(grid.beat(), Some(origin + step));
    assert_eq!(beat.start_with_markers(marker, &delay), origin + 2 * step);
}

#[test]
fn marker_allowance_needs_a_full_stable_window_and_never_accumulates() {
    let origin = at(100 * STEP);
    let mut delay = MarkerDelay::default();
    delay.follow(STEP);
    let mut beat = Beat::default();
    beat.follow(pace(origin.ns(), 1));
    let ordinary = STEP / 16;
    let miss = origin + ordinary + 1;
    for _ in 0..8 {
        let mut trial = beat;
        assert_eq!(trial.start_with_markers(miss, &delay), origin + STEP);
        delay.observe(origin, origin + 200_000);
    }
    let mut trial = beat;
    let outside = origin + ordinary + 100_001;
    assert_eq!(trial.start_with_markers(outside, &delay), origin + STEP);
    for i in 0..100 {
        let now = origin + i * STEP + ordinary + 100_000;
        assert_eq!(beat.start_with_markers(now, &delay), now);
        delay.observe(now, now + 200_000);
        // The same slot cannot be used twice.
        let mut again = beat;
        assert_eq!(
            again.start_with_markers(now, &delay),
            origin + (i + 1) * STEP
        );
    }
    let mut capped = Beat::default();
    capped.follow(pace(origin.ns(), 2));
    assert_eq!(capped.start_with_markers(miss, &delay), origin + STEP);
    delay.observe(origin, origin + ordinary);
    let mut trial = Beat::default();
    trial.follow(pace(origin.ns(), 1));
    assert_eq!(trial.start_with_markers(miss, &delay), origin + STEP);
    for _ in 0..8 {
        delay.observe(origin, origin + 200_000);
    }
    delay.follow(STEP + 1);
    delay.follow(STEP);
    let mut fresh = Beat::default();
    fresh.follow(pace(origin.ns(), 1));
    assert_eq!(fresh.start_with_markers(miss, &delay), origin + STEP);
}

#[test]
fn a_repeatable_handoff_does_not_cost_the_following_slot() {
    for hz in [60, 120, 144, 160, 170, 240] {
        let step = 1_000_000_000 / hz;
        let handoff = step / 40;
        let mut beat = Beat::default();
        let origin = at(100 * step);
        beat.follow(Pace {
            origin,
            step_ns: step,
            least: 1,
        });
        let mut delay = MarkerDelay::default();
        delay.follow(step);
        for i in 0..8 {
            let slot = origin + i * step;
            let release = beat.start_with_markers(slot - step / 2, &delay);
            assert_eq!(release, slot);
            delay.observe(release, release + handoff);
        }
        // Even a long hold needs no correction when the game is ahead.
        let mut ahead = beat;
        let next = origin + 8 * step;
        assert_eq!(ahead.start_with_markers(next - step * 3 / 4, &delay), next);
        // Miss a slot. The next simulation should start on its beat.
        let slot = next + step;
        let release = beat.start_with_markers(next + step / 4, &delay);
        assert_eq!(release + handoff, slot);
        delay.observe(release, slot);

        // The same work after an uncompensated release would arrive one
        // handoff later and wait almost a whole extra step.
        let ready = slot + step + step / 16;
        let mut later = beat;
        let missed = later.start_with_markers(ready + handoff, &delay);
        assert!(missed > ready + step / 2);
        assert_eq!(beat.start_with_markers(ready, &delay), ready);
        delay.observe(ready, ready + handoff);
        // Already late. Do not shorten the following interval again.
        assert_eq!(
            beat.start_with_markers(slot + 2 * step + step / 4, &delay),
            slot + 3 * step
        );
    }
}

#[test]
fn the_handoff_lead_tracks_the_fastest_sample_and_stays_on_the_grid() {
    let origin = at(100 * STEP);
    let mut beat = Beat::default();
    beat.follow(pace(origin.ns(), 1));
    let mut delay = MarkerDelay::default();
    delay.follow(STEP);
    for i in 0..100 {
        let slot = origin + 2 * i * STEP;
        let available = match i {
            9 => STEP / 2,
            10 => STEP / 2 + 20_000,
            _ => STEP * 3 / 4,
        };
        let release = beat.start_with_markers(slot - available, &delay);
        let lead = match i {
            0..=7 | 9 | 12..=19 => 0,
            10 => 20_000,
            _ => 120_000,
        };
        assert_eq!(release, slot - lead);
        let handoff = match i {
            11 => 0, // A sudden change cancels the lead for a full window.
            _ if i % 2 == 0 => 120_000,
            _ => 160_000,
        };
        delay.observe(release, release + handoff);
    }
    delay.follow(0);
    let next = origin + 200 * STEP;
    assert_eq!(beat.start_with_markers(next - STEP * 3 / 4, &delay), next);
}

#[test]
fn fifo_moves_the_next_start_and_grid_together_after_a_long_draw() {
    for divisor in 1..=5 {
        let period = divisor * STEP;
        let (mut beat, mut grid) = (Beat::default(), Grid::default());
        let first = at(100 * STEP);
        assert!(grid.source(first, &limits()).restart);
        beat.follow(pace(first.ns(), divisor));
        let mut now = first + period;
        let mut expected = now;
        let mut total = 0;
        for frame in 0..15 {
            let start = beat.start(now);
            assert_eq!(start, expected);
            let age = 3_000_000 + if frame == 7 { 67_000_000 } else { 0 };
            let present = start + age;
            let batch = grid.source(start, &limits()).ending_on_real(Spacing::Grid);
            let pace = pace(grid.beat().unwrap().ns(), divisor);
            let resume = beat.follow_fifo(pace, start, present);
            assert_eq!(resume, (frame == 7).then_some(start + 67_000_000));
            if let Some(origin) = resume {
                grid.resume_at(origin);
            }
            assert!(batch.real && !batch.restart);
            assert_eq!(batch.outputs() as u64, divisor);
            total += batch.outputs();
            now = present;
            expected = present + (period - 3_000_000);
        }
        assert_eq!(total as u64, divisor * 15);
    }
}

#[test]
fn fifo_ignores_small_jitter_and_a_start_already_given_to_the_game() {
    let mut beat = Beat::default();
    let p = pace(0, 2);
    beat.follow(p);
    let a = beat.start(at(0));
    assert_eq!(beat.follow_fifo(p, a, a + 1_000_000), None);
    let b = beat.start(a + 1_000_000);
    assert_eq!(beat.follow_fifo(p, b, b + 12_000_000), None);
    let c = beat.start(b + 12_000_000);
    assert_eq!(c, b + 2 * STEP);
    let next = beat.start(c + 1_000_000);
    assert_eq!(beat.follow_fifo(p, c, c + 60_000_000), None);
    assert_eq!(beat.start(next), next + 2 * STEP);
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
        beat.follow(pace(7 * STEP + 3, 1));
        let origin = beat.start(at(50 * STEP + 3)).ns();
        let (mut now, mut starts) = (origin, vec![]);
        for cost in costs {
            now = beat.start(at(now + cost * STEP / 12)).ns();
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

/// The raw grid targets the ideal slots. A batch that keeps real endpoints
/// can subsequently redistribute its samples between their actual times.
#[test]
fn raw_grid_samples_stay_on_the_beat() {
    let (mut beat, mut grid) = (Beat::default(), Grid::default());
    beat.follow(pace(1_000_000_000, 1));
    let mut now = beat.start(at(1_000_000_000)).ns();
    assert!(grid.source(at(now), &limits()).restart);
    let (mut shown, mut seed) = (now, 1u64);
    for i in 0..5000 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let work = STEP * 12 / 10 + (seed >> 33) % (STEP * 32 / 10);
        // The thread wakes up to 0.1 ms late.
        let start = beat.start(at(now + work)).ns() + (seed >> 40) % 100_000;
        let batch = grid.source(at(start), &limits());
        assert!(batch.real && !batch.restart, "{i}");
        for sample in batch.samples.samples() {
            shown += STEP;
            let shows = now + ((start - now) as f64 * f64::from(*sample)) as u64;
            assert!(shows.abs_diff(shown) < 100, "{i}: {shows} {shown}");
        }
        shown += STEP;
        // A wake up to a sixteenth late still counts as on the beat.
        assert!(
            start.abs_diff(shown) <= STEP / 16 + 100_000,
            "{i}: {start} {shown}"
        );
        assert_eq!(grid.beat().unwrap().ns(), shown);
        beat.follow(pace(grid.beat().unwrap().ns(), 1));
        now = start;
    }
}

/// A frame that slipped is not shown off the beat, and the next one is back.
#[test]
fn a_slipped_frame_is_replaced_at_the_exact_time() {
    let (mut beat, mut grid) = (Beat::default(), Grid::default());
    beat.follow(pace(0, 1));
    let mut now = beat.start(at(100 * STEP)).ns();
    grid.source(at(now), &limits());
    let mut real = 0;
    for i in 0..300 {
        let slip = if i % 10 == 9 { STEP * 4 / 10 } else { 0 };
        now = beat.start(at(now + STEP * 17 / 10)).ns() + slip;
        let batch = grid.source(at(now), &limits());
        assert_eq!(batch.real, slip == 0, "{i}");
        real += usize::from(batch.real);
        assert_eq!(grid.beat().unwrap().ns() % STEP, 0);
        beat.follow(pace(grid.beat().unwrap().ns(), 1));
    }
    assert_eq!(real, 270);
}

#[test]
fn steady_spacing_keeps_the_real_on_a_late_wake_and_leaves_the_beat_alone() {
    let mut grid = Grid::default();
    grid.source(at(100 * STEP), &limits());
    for i in 1..=100 {
        let expected = (100 + 3 * i) * STEP;
        let slip = if i % 2 == 1 { STEP / 5 } else { 0 };
        let batch = grid.source(at(expected + slip), &limits());
        assert_eq!(batch.real, slip == 0);
        let steady = batch.ending_on_real(Spacing::Grid);
        assert!(steady.real);
        assert_eq!(steady.outputs(), 3);
        assert_eq!(batch.outputs(), steady.outputs());
        if slip == 0 {
            assert_eq!(steady, batch);
        } else {
            assert_eq!(steady.samples, fgvk_policy::Plan::fixed(2).unwrap());
            assert_eq!(steady, batch.ending_on_real(Spacing::Even));
        }
        assert_eq!(grid.beat(), Some(at(expected)));
    }
}

#[test]
fn a_constant_marker_delay_does_not_move_the_midpoint() {
    let step = 6_250_000;
    let limits = Limits {
        target: 160.0,
        ..limits()
    };
    let mut grid = Grid::default();
    let origin = at(100 * step);
    grid.source(origin, &limits);
    let first = origin + 2 * step + 200_000;
    grid.source(first, &limits);
    let second = first + 2 * step;
    let batch = grid.source(second, &limits);
    // Both endpoints are 200 us late. The ideal slot is only 48.4% of
    // the way from the first marker to the second.
    assert_eq!(batch.samples.samples(), &[0.484]);
    assert_eq!(batch.ending_on_real(Spacing::Grid), batch);
    let even = batch.ending_on_real(Spacing::Even);
    assert_eq!(even.samples.samples(), &[0.5]);
    assert!(even.real && even.outputs() == 2);
    assert_eq!(grid.beat(), Some(origin + 4 * step));
}

#[test]
fn uneven_markers_can_have_even_samples_without_moving_the_slots() {
    for count in 1..=5 {
        let mut grid = Grid::default();
        let start = at(100 * STEP);
        let end = start + count * STEP + STEP / 16;
        // Establish cadence before a five-output gap exercises full capacity.
        grid.source(start - STEP, &limits());
        grid.source(start, &limits());
        let batch = grid.source(end, &limits());
        assert!(batch.exact && batch.real);
        let even = batch.ending_on_real(Spacing::Even);
        assert_eq!(even.outputs() as u64, count);
        assert_eq!(grid.beat(), Some(start + count * STEP));
        assert_eq!(
            even,
            fgvk_policy::resample::Batch {
                samples: fgvk_policy::Plan::fixed(count as usize - 1).unwrap(),
                ..batch
            }
        );
        if count > 1 {
            assert_ne!(batch.samples, even.samples);
        }
        for other in [
            fgvk_policy::resample::Batch {
                real: false,
                samples: fgvk_policy::Plan::default(),
                ..batch
            },
            fgvk_policy::resample::Batch {
                exact: false,
                ..batch
            },
        ] {
            assert_eq!(other.ending_on_real(Spacing::Even), other);
            assert_eq!(other.ending_on_real(Spacing::Grid), other);
        }
    }
}

#[test]
fn a_lower_cap_and_a_stop_are_followed() {
    let mut beat = Beat::default();
    assert_eq!(beat.start(at(5)).ns(), 5);
    beat.follow(pace(0, 3));
    let first = beat.start(at(10 * STEP - 5)).ns();
    assert_eq!(first, 10 * STEP);
    // Shortly after a beat still counts as on it.
    assert_eq!(beat.start(at(first + STEP)).ns(), first + 3 * STEP);
    assert_eq!(
        beat.start(at(first + 6 * STEP + 1000)).ns(),
        first + 6 * STEP + 1000
    );
    assert_eq!(beat.start(at(first + 9 * STEP)).ns(), first + 9 * STEP);
    beat.stop();
    assert_eq!(beat.start(at(12345)).ns(), 12345);
}

#[test]
fn periods_beyond_the_wait_budget_stay_with_the_normal_limiter() {
    let mut beat = Beat::default();
    assert!(supports_cap(0));
    for cap in 1..4 {
        assert!(!supports_cap(cap));
        assert_eq!(source_period(170., cap), None);
        beat.follow_source(1_000_000_000u64.div_ceil(u64::from(cap)));
        assert!(!beat.running());
    }
    assert!(supports_cap(4));
    beat.follow_source(250_000_000);
    assert!(beat.running());
}

#[test]
fn fractional_caps_keep_the_source_and_output_rates_separate() {
    let target = 170.0;
    for cap in [0, 34, 85, 170, 200] {
        assert_eq!(source_period(target, cap), None);
    }
    for cap in [80, 82, 83, 84, 120, 162, 165] {
        let period = source_period(target, cap).unwrap();
        let mut beat = Beat::default();
        let mut grid = Grid::default();
        let mut t = at(1_000_000_000);
        let limits = Limits {
            target,
            exact: true,
            ..limits()
        };
        grid.capped_source(t, &limits);
        let mut outputs = 0;
        beat.follow_source(period);
        beat.start(t);
        for _ in 0..cap * 10 {
            let next = beat.start(t + period * 95 / 100);
            assert_eq!(next.since(t), period);
            t = next;
            let batch = grid.capped_source(t, &limits);
            assert!(batch.real);
            outputs += batch.outputs();
        }
        assert_eq!(outputs, 1700, "{cap}");
        let late = t + period + 1_000_000;
        assert_eq!(beat.start(late), late);
        assert_eq!(beat.start(late + 1), late + period);
    }
}
