// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use super::*;
use crate::{
    beat::Beat,
    latency::{catch_up, Release},
    pacing::Pacer,
    profile::{CopyMode, Device, Output as Way, Resources, Startup},
    resample::{Display, Ready},
    source::{Deadline, RateChange},
};
use core::cell::{Cell, RefCell};

#[test]
fn only_a_blocked_admission_after_the_last_slot_counts() {
    let mut frame = Source {
        at: Time::from_ns(100),
        admitted: Time::from_ns(200),
        ..Source::default()
    };
    assert_eq!(frame.overdue(), 0);
    for (slot, expected) in [(50, 100), (100, 100), (175, 25), (200, 0), (250, 0)] {
        frame.waited_for = Some(Time::from_ns(slot));
        assert_eq!(frame.overdue(), expected);
    }
}

#[test]
fn admission_stalls_do_not_turn_steady_pairs_into_single_and_triple_outputs() {
    let limits = Limits {
        target: 170.0,
        multiplier: 2,
        capacity: 4,
        whole: true,
        exact: false,
    };
    let mut sources = Grid::default();
    let mut admissions = Grid::default();
    let mut counts = [0; 40];
    for i in 0..40 {
        let at = Time::from_ns(10_000_000 + i * 11_764_706);
        let frame = Source {
            at,
            waited_for: Some(at + 3_500_000),
            admitted: at + (i % 2) * 3_600_000,
            ..Source::default()
        };
        let batch = sources.present(frame.source_time(None), frame.overdue(), &limits);
        assert_eq!(batch.outputs(), if i == 0 { 1 } else { 2 });
        counts[i as usize] = admissions.source(frame.admitted, &limits).outputs();
        let started = at - 5_000_000;
        assert_eq!(frame.source_time(Some(started)), started);
    }
    assert!(counts.windows(2).any(|pair| pair == [3, 1]));
}

const TARGETS: [u32; 10] = [0, 20, 60, 100, 144, 160, 170, 240, 360, 1000];
const CAPS: [u32; 18] = [
    0, 1, 3, 4, 10, 20, 29, 30, 33, 34, 60, 72, 80, 82, 85, 155, 200, 1000,
];

fn profile(target: u32, cap: u32) -> Profile<'static> {
    Profile {
        startup: Startup {
            provisioned: true,
            image_compatibility: false,
            allow_fp16: true,
            output: Way::Auto,
            compatibility: false,
            buffer_copy: None,
            isolate_output: true,
            isolated_overlap: true,
            prefer_mailbox: false,
            anti_lag_target: true,
            tuning: crate::tuning::Tuning::DEFAULT,
            copy_queue: CopyMode::Auto,
        },
        device: Device { gpu: None },
        resources: Resources {
            optical_flow: true,
            dll: 0,
            multiplier: Multiplier::Five,
            scale: 1.0,
            lighter: false,
            target,
        },
        enabled: true,
        base_fps_cap: cap,
    }
}

// One stable checksum per 640-frame run. Mix the actual integer timestamps
// and floating point bits, independent of Debug, platform and std hashers.
#[derive(Default)]
struct Record(u64);

impl Record {
    fn add(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(11) ^ value).wrapping_mul(0x9e3779b97f4a7c15);
    }

    fn time(&mut self, at: Option<Time>) {
        self.add(at.unwrap_or(Time::NEVER).ns());
    }

    fn outputs(&mut self, source: Source, batch: Option<Batch>, display: &mut Display) {
        self.add(u64::from(batch.is_some()));
        let Some(b) = batch else { return };
        let ready = source.admitted + source.at.ns() % 3_000_000;
        let times = display.times(
            Ready {
                arrival: source.admitted,
                now: ready,
                finished: Some(ready),
                fifo: source.fifo,
            },
            &b,
        );
        if b.outputs() > 0 {
            display.sent(times[b.outputs() - 1], b.step_ns);
        }
        self.add(b.outputs() as u64);
        self.add(u64::from(b.real));
        self.add(b.step_ns);
        self.add(b.span_ns);
        self.add(b.early_ns as u64);
        self.add(u64::from(b.restart));
        self.add(u64::from(b.exact));
        for sample in b.samples.samples() {
            self.add(u64::from(sample.to_bits()));
        }
        for slot in times {
            self.add(slot.ns());
        }
    }
}

struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.0 >> 24
    }
}

// Track each command as well as the next wake. Two different commands
// can let the current source through at the same time.
#[derive(Default)]
struct Starts {
    beat: RefCell<Beat>,
    queried: Cell<bool>,
    event: Cell<[u64; 6]>,
    max_fps: u32,
}

impl Limiter for Starts {
    fn max_fps(&self) -> u32 {
        self.max_fps
    }
    fn started(&self, marker: u64) -> Option<Time> {
        self.queried.set(true);
        (marker != 0).then_some(Time::from_ns(marker))
    }

    fn follow_source(&self, period: u64) {
        self.event.set([1, period, 0, 0, 0, 0]);
        self.beat.borrow_mut().follow_source(period);
    }

    fn follow(&self, pace: Option<Pace>, learn: bool) {
        if let Some(p) = pace {
            self.event
                .set([2, p.origin.ns(), p.step_ns, p.least, u64::from(learn), 0]);
            self.beat.borrow_mut().follow(p);
        } else {
            self.event.set([3, 0, 0, 0, 0, 0]);
            self.beat.borrow_mut().stop();
        }
    }

    fn follow_fifo(&self, p: Pace, start: Time, present: Time) -> Option<Time> {
        self.event.set([
            4,
            p.origin.ns(),
            p.step_ns,
            p.least,
            start.ns(),
            present.ns(),
        ]);
        self.beat.borrow_mut().follow_fifo(p, start, present)
    }
}

#[test]
fn input_cap_uses_whole_slots_and_leaves_the_target_unchanged() {
    for fifo in [false, true] {
        for (requested, divisor) in [(0, 1), (200, 1), (85, 2), (60, 3), (34, 5)] {
            let p = profile(170, 23);
            let mut rate = Rate::new(p.resources.multiplier);
            let starts = Starts {
                max_fps: requested,
                ..Default::default()
            };
            for i in 0..15 {
                let at = Time::from_ns(1_000_000_000 + i * divisor * interval(170.));
                let source = Source {
                    at,
                    admitted: at,
                    fifo,
                    marker: at.ns() - 2_000_000,
                    ..Source::default()
                };
                let goal = rate.limit(
                    p,
                    Route::Whole,
                    source,
                    Some(&starts),
                    |_, _, _| {},
                    || Some(240.),
                );
                assert_eq!(goal.cap.fps, 170. / divisor as f64);
                assert!(goal.started.is_some());
                let batch = rate.resample(goal, Some(&starts)).unwrap();
                assert_eq!(batch.step_ns, interval(170.));
                assert_eq!(starts.event.get()[3], divisor);
            }
        }
    }
}

#[test]
fn game_controlled_waits_keep_the_output_clock_and_never_schedule_reflex() {
    for fifo in [false, true] {
        for (target, user, cap) in [(0, 0, 80.), (0, 60, 60.), (160, 0, 80.), (160, 40, 80.)] {
            let mut p = profile(target, user);
            p.resources.multiplier = if target == 0 {
                Multiplier::Two
            } else {
                Multiplier::Five
            };
            p.startup.tuning.rules.set(Rule::OptimizeWaits, 0);
            let mut rate = Rate::new(p.resources.multiplier);
            let link = Starts::default();
            for i in 0..32 {
                let at = Time::from_ns(1_000_000_000 + i * interval(cap));
                let source = Source {
                    at,
                    admitted: at,
                    fifo,
                    marker: at.ns() - 3_000_000,
                    ..Source::default()
                };
                let goal = rate.limit(
                    p,
                    Route::Whole,
                    source,
                    Some(&link),
                    |_, _, _| {},
                    || Some(160.),
                );
                assert_eq!(goal.cap.fps, cap);
                assert_eq!(goal.driver_cap(), 0.);
                assert_eq!(goal.started, None);
                let batch = rate.resample(goal, Some(&link));
                if target == 0 {
                    assert!(batch.is_none());
                } else {
                    let batch = batch.unwrap();
                    assert!(!batch.exact);
                    assert_eq!(batch.step_ns, 6_250_000);
                    if i > 0 {
                        assert_eq!(batch.outputs(), (160. / cap) as usize);
                    }
                }
                assert!(!link.queried.get());
                assert_eq!(link.event.get(), [0; 6]);
            }
        }
    }
}

#[test]
fn target_divisor_and_driver_cap_are_independent_of_the_saved_fixed_limit() {
    let markers = Starts::default();
    for selection in 1..=4 {
        for cap in [0, 40] {
            let mut profile = profile(160, cap);
            profile
                .startup
                .tuning
                .rules
                .set(Rule::Multiplier, selection);
            profile.startup.tuning.rules.set(Rule::ReflexLimit, 0);
            let mut rate = Rate::new(Multiplier::Five);
            let divisor = selection + 1;
            for _ in 0..3 {
                let goal = rate.limit(
                    profile,
                    Route::Whole,
                    Source::default(),
                    Some(&markers),
                    |_, _, _| {},
                    || Some(160.),
                );
                assert_eq!(rate.fixed(), usize::from(divisor));
                assert_eq!(goal.cap.fps, 160. / f64::from(divisor));
                assert_eq!(goal.driver_cap(), goal.cap.fps);
            }
            let goal = rate.limit(
                profile,
                Route::Whole,
                Source {
                    marker: 1_000_000_000,
                    ..Source::default()
                },
                Some(&markers),
                |_, _, _| {},
                || Some(160.),
            );
            assert_eq!(goal.driver_cap(), 0.);
            assert_eq!(
                rate.resample(goal, Some(&markers)).unwrap().step_ns,
                6_250_000
            );
        }
    }
}

#[test]
fn every_manual_control_keeps_variable_workloads_ordered() {
    let mut noise = Noise(42);
    for &rule in Rule::ALL {
        let (_, lo, hi, _) = rule.spec();
        for n in lo..=hi {
            let mut rules = Rules::default();
            rules.set(rule, n);
            for route in [Route::Free, Route::Whole] {
                let mut p = profile(160, 0);
                p.startup.tuning.rules = rules;
                let mut rate = Rate::new(Multiplier::Five);
                let mut display = Display::configured(rules);
                let starts = Starts::default();
                let mut t = 1_000_000_000;
                for i in 0..180 {
                    let mut frame = source(i, Scenario::Variable, &mut t, &mut noise);
                    if i < 90 {
                        frame.marker = 0;
                    }
                    frame.fifo = i % 3 == 0;
                    let goal =
                        rate.limit(p, route, frame, Some(&starts), |_, _, _| {}, || Some(170.));
                    let batch = rate.resample(goal, Some(&starts)).unwrap();
                    assert!(batch.outputs() <= 5 && batch.step_ns > 0);
                    let ready = frame.admitted + 1_000_000;
                    let times = display.times(
                        Ready {
                            arrival: frame.admitted,
                            now: ready,
                            finished: Some(ready),
                            fifo: frame.fifo,
                        },
                        &batch,
                    );
                    let shown = &times[..batch.outputs()];
                    assert!(shown.iter().all(|&t| t >= ready), "{rule:?} = {n}");
                    assert!(shown.windows(2).all(|a| a[0] <= a[1]), "{rule:?} = {n}");
                    if let Some(&last) = shown.last() {
                        display.sent(last, batch.step_ns);
                    }
                }
            }
        }
    }
}

#[test]
fn driver_headroom_changes_only_the_reflex_request() {
    for percent in [0, 8, 20] {
        let mut p = profile(160, 0);
        p.startup.tuning.headroom = percent;
        let starts = Starts::default();
        for route in [Route::Whole, Route::Fixed] {
            let mut rate = Rate::new(p.resources.multiplier);
            let goal = rate.limit(
                p,
                route,
                Source {
                    marker: 1_000_000_000,
                    ..Source::default()
                },
                Some(&starts),
                |_, _, _| {},
                || Some(160.0),
            );
            let expected = if route == Route::Whole {
                1.0 + f64::from(percent) / 100.0
            } else {
                1.0
            };
            assert_eq!(goal.driver_cap(), goal.cap.fps * expected);
            if route == Route::Whole {
                assert_eq!(
                    rate.resample(goal, Some(&starts)).unwrap().step_ns,
                    6_250_000
                );
            }
        }
    }
}

#[test]
fn game_cap_changes_never_limit_target_slots() {
    for fifo in [false, true] {
        let mut rate = Rate::new(Multiplier::Five);
        let mut time = Time::from_ns(1_000_000_000);
        let step = interval(170.);
        // 34 FPS while the 85 FPS game cap still applies, then recover.
        // The producer has all four generated images from the start.
        for i in 0..=120 {
            let source = Source {
                at: time,
                admitted: time,
                spare_ns: Some(if i > 80 { 21_000_000 } else { 0 }),
                fifo,
                ..Source::default()
            };
            let goal = rate.limit(
                profile(170, 0),
                Route::Whole,
                source,
                None::<&Starts>,
                |_, _, _| {},
                || None,
            );
            let full = (80..96).contains(&i);
            assert_eq!(goal.cap.fps, if full { 34. } else { 85. });
            assert_eq!(goal.can_delay_release(), !full);
            let batch = rate.resample(goal, None::<&Starts>).unwrap();
            assert_eq!(batch.step_ns, step);
            if i > 0 {
                assert!(batch.real && !batch.restart);
                assert_eq!(batch.outputs(), if i <= 96 { 5 } else { 2 });
            }
            time = time + if i < 96 { 5 * step } else { 2 * step };
        }
    }
}

#[test]
fn recovery_limit_only_affects_output_spacing() {
    for fifo in [false, true] {
        for tolerance in [0, 10, 50] {
            for limit in [0, 10, 50] {
                let mut p = profile(170, 0);
                p.startup.tuning.rules.set(Rule::Tolerance, tolerance);
                p.startup.tuning.rules.set(Rule::RecoveryLimit, limit);
                let mut rate = Rate::new(Multiplier::Five);
                let t = Time::from_ns(1_000_000_000);
                let step = interval(170.);
                for i in 0..2 {
                    let now = t + i * step;
                    let goal = rate.limit(
                        p,
                        Route::Whole,
                        Source {
                            fifo,
                            at: now,
                            admitted: now,
                            ..Source::default()
                        },
                        None::<&Starts>,
                        |_, _, _| unreachable!(),
                        || Some(170.),
                    );
                    assert_eq!(goal.cap.fps, 85.);
                    let batch = rate.resample(goal, None::<&Starts>).unwrap();
                    assert_eq!(batch.step_ns, step);
                    assert_eq!(batch.target_step_ns, step);
                    assert_eq!(batch.whole, i == 1);
                }
            }
        }
    }
}

#[test]
fn losing_all_timing_after_a_heavy_scene_releases_only_the_inferred_cap() {
    for fifo in [false, true] {
        for (user, manual, fastest) in [(0, 0, 2), (82, 0, 2), (0, 4, 5)] {
            let mut profile = profile(170, user);
            profile.startup.tuning.rules.set(Rule::Multiplier, manual);
            let mut rate = Rate::new(Multiplier::Five);
            let mut now = Time::from_ns(1_000_000_000);
            let mut changes = 0;
            let mut counted = 0;
            for i in 0..1800 {
                let source = Source {
                    at: now,
                    admitted: now,
                    spare_ns: (i < 300).then_some(0),
                    fifo,
                    ..Source::default()
                };
                let goal = rate.limit(
                    profile,
                    Route::Whole,
                    source,
                    None::<&Starts>,
                    |_, _, _| changes += 1,
                    || Some(240.),
                );
                let cap = goal.cap.fps;
                let variable = rate.lowest.variable();
                let batch = rate.resample(goal, None::<&Starts>).unwrap();
                assert!(batch.real && batch.outputs() <= 5);
                if (120..370).contains(&i) {
                    assert_eq!(cap, 34.);
                }
                if i >= 400 {
                    assert_eq!(cap, 170. / fastest as f64);
                    assert_eq!(variable, manual == 0);
                }
                // Still heavy and completely unobserved, with the cap lifted.
                if (440..790).contains(&i) {
                    counted += batch.outputs();
                }
                if i >= 850 {
                    assert_eq!(batch.outputs(), fastest);
                    assert!(batch.step_ns.abs_diff(5_882_352) <= 1);
                }
                let work = if i < 800 { 28_571_429 } else { 7_692_308 };
                now = now + work.max(interval(cap));
            }
            if manual == 0 {
                // Ten seconds at 35 real FPS still cover the 170 FPS grid.
                assert!(counted.abs_diff(1700) <= 1, "{counted}");
                assert_eq!(changes, 2);
            }
        }
    }
}

#[test]
fn missing_samples_do_not_cycle_the_cap_and_full_recovery_rearms_it() {
    let p = profile(170, 0);
    let mut rate = Rate::new(Multiplier::Five);
    let mut now = Time::from_ns(1_000_000_000);
    let mut changes = 0;
    for i in 0..1800 {
        // Measurements disappear only at the slower cap. Returning data
        // must not cause another attempt while the game is still slow.
        let source = Source {
            at: now,
            admitted: now,
            spare_ns: (rate.fixed() == 2 || i >= 900).then_some(0),
            ..Source::default()
        };
        let goal = rate.limit(
            p,
            Route::Whole,
            source,
            None::<&Starts>,
            |_, _, _| changes += 1,
            || None,
        );
        if (220..900).contains(&i) {
            assert!(rate.lowest.variable());
            assert_eq!(goal.cap.fps, 85.);
            assert_eq!(changes, 2);
        }
        if i >= 1150 {
            assert!(!rate.lowest.variable());
            // The second heavy scene starts after frame 1200, exactly on
            // a window boundary. Five groups of 16 confirm it.
            assert_eq!(goal.cap.fps, if i < 1280 { 85. } else { 34. });
        }
        let work = if (900..1200).contains(&i) {
            7_692_308
        } else {
            28_571_429
        };
        now = now + work.max(interval(goal.cap.fps));
        rate.resample(goal, None::<&Starts>);
    }
    assert_eq!(changes, 3);
}

#[test]
fn fifo_keeps_a_lower_target_with_and_without_simulation_markers() {
    let starts = Starts::default();
    for exact in [false, true] {
        let p = profile(160, 0);
        let mut rate = Rate::new(p.resources.multiplier);
        for i in 0..128 {
            let now = 1_000_000_000 + i * 12_500_000;
            let source = Source {
                at: Time::from_ns(now),
                admitted: Time::from_ns(now),
                fifo: true,
                marker: if exact { now } else { 0 },
                ..Source::default()
            };
            let goal = rate.limit(
                p,
                Route::Whole,
                source,
                Some(&starts),
                |_, _, _| {},
                || Some(240.),
            );
            let batch = rate.resample(goal, Some(&starts)).unwrap();
            assert_eq!(batch.step_ns, 6_250_000);
            if i > 0 {
                assert!(batch.real);
                assert_eq!(batch.outputs(), 2);
            }
        }
    }
}

#[test]
fn refreshed_cap_and_grid_change_on_their_own_boundaries() {
    // The new refresh limits the source immediately. The grid follows a frame later.
    let p = profile(170, 82);
    let mut rate = Rate::new(p.resources.multiplier);
    let starts = Starts::default();
    for (marker, fps, step) in [
        (1_000_000_000, 120.0, 5_882_352),
        (1_025_000_000, 120.0, 8_333_333),
    ] {
        let source = Source {
            at: Time::from_ns(marker + 3_000_000),
            admitted: Time::from_ns(marker + 4_000_000),
            marker,
            ..Source::default()
        };
        let goal = rate.limit(
            p,
            Route::Whole,
            source,
            Some(&starts),
            |_, _, _| unreachable!(),
            || Some(120.0),
        );
        assert_eq!(goal.cap.fps, fps);
        assert_eq!(goal.driver_cap(), fps * 1.08);
        let batch = rate.resample(goal, Some(&starts)).unwrap();
        assert_eq!(batch.step_ns, step);
        assert!(batch.restart);
    }
}

#[test]
fn a_mode_change_stops_the_beat_without_reading_a_marker() {
    let p = profile(160, 0);
    let mut rate = Rate::new(p.resources.multiplier);
    let starts = Starts::default();
    let source = Source {
        marker: 77,
        ..Source::default()
    };
    let goal = rate.limit(
        p,
        Route::Fixed,
        source,
        Some(&starts),
        |_, _, _| {},
        || None,
    );
    assert!(!starts.queried.get());
    assert_eq!(goal.driver_cap(), goal.cap.fps);
    assert!(rate.resample(goal, Some(&starts)).is_none());
    assert_eq!(starts.event.get()[0], 3);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    NoMarkers,
    NoLimiter,
    ModeChange,
    FreeGrid,
    FreeWithoutLimiter,
    Fifo,
    MissingMarkers,
    RoundedRefresh,
    Variable,
    AlternatingFifo,
}

// Repeated scenarios use different jitter from the same deterministic stream.
const SCENARIOS: [Scenario; 12] = [
    Scenario::NoMarkers,
    Scenario::NoLimiter,
    Scenario::ModeChange,
    Scenario::FreeGrid,
    Scenario::FreeWithoutLimiter,
    Scenario::Fifo,
    Scenario::MissingMarkers,
    Scenario::Fifo,
    Scenario::RoundedRefresh,
    Scenario::Variable,
    Scenario::AlternatingFifo,
    Scenario::AlternatingFifo,
];

fn source(i: usize, path: Scenario, t: &mut u64, noise: &mut Noise) -> Source {
    use Scenario::*;
    *t += if i % 157 == 146 {
        300_000_000
    } else if matches!(path, RoundedRefresh | Variable | AlternatingFifo) {
        4_000_000 + noise.next() % 30_000_000
    } else {
        11_764_706 + noise.next() % 300_000
    };
    let missing = path == NoMarkers
        || path == MissingMarkers && i.is_multiple_of(4)
        || (375..401).contains(&i);
    let marker = if missing { 0 } else { *t };
    let stall = if i % 89 == 77 { 60_000_000 } else { 0 };
    let at = Time::from_ns(*t + 3_000_000 + noise.next() % 500_001 + stall);
    let waited_for = (i % 4 != 3).then_some(at + noise.next() % 6_000_000);
    let fifo = path == Fifo || path == AlternatingFifo && i % 2 == 1;
    let admitted = at + noise.next() % 7_000_000;
    Source {
        at,
        admitted,
        spare_ns: Some(0),
        waited_for,
        fifo,
        marker,
    }
}

fn play(target: u32, cap: u32, path: Scenario, noise: &mut Noise) -> u64 {
    use Scenario::*;
    let mut p = profile(target, cap);
    let mut rate = Rate::new(p.resources.multiplier);
    let mut pacer = Pacer::default();
    let mut display = Display::default();
    let mut release = Release::default();
    let mut reset = 0;
    let mut record = Record::default();
    let starts = Starts::default();
    let link = (!matches!(path, NoLimiter | FreeWithoutLimiter)).then_some(&starts);
    let mut t = 5_000_000_000;
    for i in 0..640 {
        // Live disable, a stretch at fixed multipliers, then a mode change.
        p.enabled = !(475..485).contains(&i);
        p.resources.target = if (510..540).contains(&i) { 0 } else { target };
        p.resources.multiplier = if p.resources.target > 0 {
            Multiplier::Five
        } else {
            [
                Multiplier::Two,
                Multiplier::Three,
                Multiplier::Four,
                Multiplier::Five,
            ][i / 40 % 4]
        };
        let resample = path != ModeChange && !(540..545).contains(&i);
        let hz = match i {
            0..=239 => (path == RoundedRefresh).then_some(144.000009),
            240..=479 => Some(169.99998),
            _ => Some(120.0),
        };
        let source = source(i, path, &mut t, noise);
        let admitted = source.admitted;
        let route = if !resample {
            Route::Fixed
        } else if matches!(path, FreeGrid | FreeWithoutLimiter) {
            Route::Free
        } else {
            Route::Whole
        };
        let goal = rate.limit(
            p,
            route,
            source,
            link,
            |_, _, _| {
                reset += 1;
                pacer.reset_outputs();
            },
            || hz,
        );
        let Cap {
            fps: cap,
            automatic,
            change,
        } = goal.cap;
        let fixed = rate.fixed();
        let start = goal.started;
        let interval = interval(cap);
        let delayed = i % 3 != 0 && interval > 0 && p.active();
        let slowest = goal.prediction_interval(delayed, interval);
        let adjust = goal.can_delay_release();
        let Deadline {
            return_ns: due,
            late_ns: late,
        } = pacer.cap(admitted.ns(), cap, change);
        let batch = rate.resample(goal, link);
        if batch.is_none() {
            rate.shown();
        }
        let query = starts.queried.take();
        let event = starts.event.take();
        let wake = link.map(|s| s.beat.borrow_mut().start(admitted));
        let beat = rate.grid.beat();
        record.add(fixed as u64);
        record.add(cap.to_bits());
        record.add(u64::from(automatic));
        record.add(u64::from(change == RateChange::PreservePhase));
        record.add(due);
        record.add(late);
        record.add(reset as u64);
        record.time(start);
        record.add(u64::from(query));
        record.add(slowest);
        for value in event {
            record.add(value);
        }
        record.time(wake);
        record.time(beat);
        record.outputs(source, batch, &mut display);
        // Exercise the wait decisions separately from the captured source.
        let caught = catch_up(admitted.ns(), due, interval);
        let now = caught.unwrap_or(admitted.ns());
        let lead = due as i64 - now as i64 - late as i64;
        let delay = release.update(slowest > 0 && adjust, lead, interval as i64);
        record.add(now);
        record.add(due + delay as u64);
    }
    record.0
}

// Originally recorded from the dispatch planner at 8ed60dba. The fallback
// columns now reflect passive rate selection without cap trials.
// Each row holds the target, saved fixed cap, then one checksum per path.
// Only fixed intervals, including frames 510..540, apply the saved cap.
#[test]
fn rate_decisions_match_the_recorded_renderer() {
    let mut rows = include_str!("../../tests/golden/rate.txt").lines();
    let mut noise = Noise(0x971d65da96bcee84);
    for target in TARGETS {
        for cap in CAPS {
            let mut row = rows.next().unwrap().split_ascii_whitespace();
            assert_eq!(row.next().unwrap().parse::<u32>().unwrap(), target);
            assert_eq!(row.next().unwrap().parse::<u32>().unwrap(), cap);
            for (column, path) in SCENARIOS.into_iter().enumerate() {
                let expected = u64::from_str_radix(row.next().unwrap(), 16).unwrap();
                let actual = play(target, cap, path, &mut noise);
                assert_eq!(
                    actual, expected,
                    "target={target} cap={cap} scenario={path:?} column={column}"
                );
            }
            assert!(row.next().is_none());
        }
    }
    assert!(rows.next().is_none());
}

/// Print a candidate recording for diffing against the checked-in decisions.
#[test]
#[ignore = "only when reviewing an intentional policy change"]
fn print_rate_decisions() {
    extern crate std;
    let mut noise = Noise(0x971d65da96bcee84);
    for target in TARGETS {
        for cap in CAPS {
            std::print!("{target} {cap}");
            for path in SCENARIOS {
                std::print!(" {:016x}", play(target, cap, path, &mut noise));
            }
            std::println!();
        }
    }
}
