// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Proofs with Kani, run by `scripts/dev.sh check-rust-proofs`.
use super::*;
use crate::{
    profile::{CopyMode, Device, Output as Mode, Resources, Startup},
    proofs::{any_time, any_up_to},
};
use core::cell::Cell;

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

// Configuration reserves the five-output model whenever a target is set.
fn profile(target: u32, cap: u32) -> Profile<'static> {
    Profile {
        startup: Startup {
            provisioned: true,
            image_compatibility: false,
            allow_fp16: true,
            output: Mode::Auto,
            compatibility: false,
            buffer_copy: None,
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

#[derive(Default)]
struct Markers {
    start: Option<Time>,
    queried: Cell<bool>,
    stopped: Cell<bool>,
}

impl Limiter for Markers {
    fn started(&self, _: u64) -> Option<Time> {
        self.queried.set(true);
        self.start
    }

    fn follow(&self, pace: Option<Pace>, learn: bool) {
        assert!(pace.is_none() && !learn);
        self.stopped.set(true);
    }

    fn follow_source(&self, _: u64) {
        unreachable!()
    }

    fn follow_fifo(&self, _: Pace, _: Time, _: Time) -> Option<Time> {
        unreachable!()
    }
}

/// A pending marker cannot own the next wait once the target or generation
/// is disabled, or on a present which must deliver a mode change.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(kissat)]
fn leaving_target_pacing_stops_the_limiter() {
    let mut rate = Rate::new(Multiplier::Five);
    let mut p = profile(if kani::any() { 170 } else { 0 }, 0);
    p.enabled = kani::any();
    let route = if p.active() && p.resources.target != 0 {
        Route::Fixed
    } else {
        Route::Whole
    };
    rate.grid.resume_at(any_time());
    let link = Markers {
        start: Some(any_time()),
        ..Markers::default()
    };
    let goal = rate.limit(
        p,
        route,
        Source::default(),
        Some(&link),
        |_, _, _| {},
        || None,
    );
    assert!(!link.queried.get());
    assert!(goal.started.is_none());
    assert!(rate.resample(goal, Some(&link)).is_none());
    assert!(rate.grid.beat().is_none() && link.stopped.get());
}

/// A newly discovered display limit affects the cap immediately. Only
/// the next batch can select a divisor using that new refresh. Exercise
/// the same boundary with a simultaneous user edit and a missing marker.
#[kani::proof]
#[kani::solver(kissat)]
#[kani::unwind(7)]
fn a_refresh_and_cap_edit_keep_the_right_divisor() {
    let mut rate = Rate::new(Multiplier::Two);
    let link = Markers {
        start: kani::any::<bool>().then(any_time),
        ..Markers::default()
    };
    let mut p = profile(170, 82);
    let source = Source {
        admitted: any_time(),
        ..Source::default()
    };
    let hz = if kani::any() { 120.0 } else { 144.0 };
    let first = rate.limit(
        p,
        Route::Whole,
        source,
        Some(&link),
        |_, _, _| {},
        || Some(hz),
    );
    assert_eq!(first.cap.fps, hz / 3.0);
    let limits = first.limits.unwrap();
    assert_eq!(limits.target, 170.0);
    assert_eq!(limits.multiplier, if link.start.is_some() { 5 } else { 3 });
    assert_eq!(limits.capacity, 4);

    // At 82 FPS the exact clock can use two slots. Without markers the
    // search keeps three, since two at the old 170/3 cap cannot reach
    // either refresh. An edit to 36 FPS requires four on both paths.
    if kani::any() {
        p.base_fps_cap = 36;
        rate.reset_search();
    }
    let next = Source {
        admitted: source.admitted + 1 + any_up_to(249_999_999),
        ..source
    };
    let second = rate.limit(
        p,
        Route::Whole,
        next,
        Some(&link),
        |_, _, _| {},
        || unreachable!(),
    );
    let divisor = match (p.base_fps_cap, link.start) {
        (36, _) => 4,
        (_, Some(_)) => 2,
        _ => 3,
    };
    let limits = second.limits.unwrap();
    assert_eq!(limits.target, hz);
    assert_eq!(second.cap.fps, hz / divisor as f64);
    assert!(second.cap.fps <= p.base_fps_cap as f64);
    assert_eq!(
        limits.multiplier,
        if link.start.is_some() { 5 } else { divisor }
    );
    assert_eq!(limits.capacity, 4);
}

/// A whole source keeps the cap divisor and the full output capacity.
/// There is no room for an extra release delay at maximum occupancy.
#[kani::proof]
#[kani::unwind(7)]
#[kani::solver(kissat)]
fn the_whole_source_cap_matches_its_divisor() {
    let target = 1 + any_up_to(999) as u32;
    let multiplier = 2 + any_up_to(3) as usize;
    let p = profile(target, 0);
    let mut rate = Rate::new(p.resources.multiplier);
    rate.lowest = Lowest::at_divisor(f64::from(target), multiplier);
    let link = Markers {
        start: kani::any::<bool>().then(any_time),
        ..Markers::default()
    };
    let route = match kani::any::<u8>() % 3 {
        0 => Route::Fixed,
        1 => Route::Whole,
        _ => Route::Free,
    };
    let frame = Source {
        admitted: Time::from_ns(1 + any_up_to(249_999_999)),
        ..Source::default()
    };
    let goal = rate.limit(
        p,
        route,
        frame,
        Some(&link),
        |_, _, _| unreachable!(),
        || None,
    );
    let exact = route == Route::Whole && link.start.is_some();
    assert_eq!(goal.started.is_some(), exact);
    let divisor = match route {
        Route::Fixed => multiplier,
        Route::Whole if !exact => multiplier,
        _ => 1,
    };
    assert_eq!(goal.cap.fps, f64::from(target) / divisor as f64);
    assert_eq!(
        goal.can_delay_release(),
        route != Route::Whole || exact || divisor < 5
    );
    assert!(goal.cap.automatic);
    assert_eq!(goal.limits.is_none(), route == Route::Fixed);
    if let Some(limits) = goal.limits {
        assert_eq!(limits.multiplier, if divisor == 1 { 5 } else { multiplier });
        assert_eq!(limits.capacity, 4);
        assert!(divisor <= limits.multiplier && limits.multiplier <= limits.capacity + 1);
    }
}
