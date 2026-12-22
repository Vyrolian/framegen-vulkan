// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::pacing::*;
use fgvk_policy::source::RateChange;

const MS: u64 = 1_000_000;
const DIRECT: Observation = Observation::Direct { outputs: 2 };
const DETACHED: Delivery = Delivery::Detached(Start::Chained);

fn train(mode: Observation) -> Pacer {
    let mut p = Pacer::default();
    for n in 0..=8 {
        assert_eq!(p.learned_period_ns(), None);
        p.observe(n * 20 * MS, mode);
    }
    assert_eq!(p.learned_period_ns(), Some(20 * MS));
    p
}

#[test]
fn release_needs_two_slow_blocks_and_clears_after_a_pause() {
    let mut p = train(Observation::Released);
    let mut now = 160 * MS;
    for (period, expected) in [(33, 20), (30, 30), (16, 16)] {
        for _ in 0..8 {
            now += period * MS;
            p.observe(now, Observation::Released);
        }
        assert_eq!(p.learned_period_ns(), Some(expected * MS));
    }
    now += 250 * MS + 1;
    p.observe(now, Observation::Released);
    assert_eq!(p.learned_period_ns(), None);
    assert!(p.released(now, 0, 2, Start::JustInTime).is_none());
    let batch = p.released(now, 20 * MS, 2, Start::JustInTime).unwrap();
    assert!(batch.targets().eq([now, now + 10 * MS]));
}

#[test]
fn synchronous_work_reserves_its_own_output_span() {
    let mut p = train(DIRECT);
    assert_eq!(p.readiness_ns(159 * MS, 4, DETACHED), 0);
    assert_eq!(p.readiness_ns(164 * MS, 4, Delivery::Synchronous), MS);
    assert_eq!(p.readiness_ns(164 * MS, 4, DETACHED), 16 * MS);
    assert!(p.ready(165 * MS, 4, Delivery::Synchronous).is_none());
    assert_eq!(p.ready(165 * MS, 4, DETACHED).unwrap().real_ns(), 180 * MS);
    p.observe(201 * MS, DIRECT);
    assert_eq!(p.readiness_ns(201 * MS, 2, DETACHED), 0);
    assert_eq!(p.learned_period_ns(), Some(20 * MS));
    for n in 1..=7 {
        p.observe((201 + n * 41) * MS, DIRECT);
    }
    assert_eq!(p.learned_period_ns(), None);
}

#[test]
fn bursty_released_producer_uses_full_mean_while_direct_uses_median() {
    for (mode, expected) in [(DIRECT, 10), (Observation::Released, 20)] {
        let mut p = Pacer::default();
        let mut now = 0;
        p.observe(now, mode);
        for delta in [10, 10, 10, 10, 10, 10, 10, 90] {
            now += delta * MS;
            p.observe(now, mode);
        }
        assert_eq!(p.learned_period_ns(), Some(expected * MS));
    }
}

#[test]
fn completion_pacing_changes_detached_acceleration_threshold() {
    for completion in [false, true] {
        let mut p = train(DIRECT);
        for n in 1..=2 {
            p.output_wait(MS, Some(DETACHED));
            if completion {
                p.completion_wait(MS);
            }
            p.observe((160 + n * 18) * MS, DIRECT);
        }
        assert_eq!(
            p.learned_period_ns(),
            if completion { None } else { Some(20 * MS) }
        );
    }
}

#[test]
fn retained_phase_limits_holds_and_ignores_small_overshoot() {
    let mut p = train(Observation::Released);
    let first = p.released(160 * MS, 0, 2, Start::Chained).unwrap();
    p.complete(first.real_ns() + 6 * MS, MS as i64);
    // Exactly half a slot of overshoot after the shift stays on phase.
    assert_eq!(
        p.released(180 * MS, 0, 2, Start::Chained)
            .unwrap()
            .real_ns(),
        191 * MS
    );
    let held = p.released(192 * MS, 0, 2, Start::Chained).unwrap();
    assert_eq!(held.real_ns(), 209_500_000);
    let jit = p.released(205 * MS, 0, 2, Start::JustInTime).unwrap();
    assert_eq!(jit.real_ns(), 215 * MS);
    assert_eq!(
        p.released(220 * MS, 0, 2, Start::Chained)
            .unwrap()
            .real_ns(),
        235 * MS
    );
}

#[test]
fn whole_slot_debt_suppresses_sixteen_holds() {
    let mut p = Pacer::default();
    let run = |p: &mut Pacer, now| {
        p.released(now, 20 * MS, 2, Start::Chained)
            .unwrap()
            .real_ns()
    };
    assert_eq!(run(&mut p, 0), 10 * MS);
    assert_eq!(run(&mut p, 10 * MS), 20 * MS);
    for n in 1..=16 {
        let now = (10 + n * 19) * MS;
        assert_eq!(run(&mut p, now), now + 10 * MS);
    }
    assert_eq!(run(&mut p, 333 * MS), 344 * MS);
}

#[test]
fn detached_fixed_must_stay_within_one_slot_of_the_cap() {
    let mut p = Pacer::default();
    let _ = p.cap(0, 50., RateChange::Restart);
    assert!(p
        .capped(11 * MS, 20 * MS, 100., 2, CapMode::Fixed)
        .is_none());
    assert!(p
        .capped(30 * MS, 20 * MS, 100., 2, CapMode::DetachedFixed)
        .is_none());
    let late = p
        .capped(30 * MS - 1, 20 * MS, 100., 2, CapMode::DetachedFixed)
        .unwrap();
    assert_eq!(late.real_ns(), 40 * MS - 1);
    assert!(p
        .capped(31 * MS, 40 * MS, 100., 2, CapMode::Fixed)
        .is_none());
    assert!(p
        .capped(31 * MS, 40 * MS, 100., 1, CapMode::Target)
        .is_some());
}

#[test]
fn cap_reclaims_a_learned_source_after_eight_batches() {
    let mut p = train(DIRECT);
    let _ = p.cap(160 * MS, 50., RateChange::Restart);
    for n in 0..8 {
        let now = (160 + n * 20) * MS;
        if n > 0 {
            p.observe(now, DIRECT);
        }
        let _ = p
            .capped(now, now + 20 * MS, 100., 2, CapMode::Fixed)
            .unwrap();
        assert_eq!(
            p.readiness_ns(now, 2, DETACHED),
            if n < 7 { 20 * MS } else { 0 }
        );
    }
    p.output_wait(MS, Some(DETACHED));
    assert_eq!(p.readiness_ns(300 * MS, 2, DETACHED), 20 * MS);
    assert_eq!(p.readiness_ns(300 * MS, 2, Delivery::Synchronous), 0);
}

#[test]
fn invalid_counts_or_extreme_timestamps_never_wrap() {
    let mut p = train(DIRECT);
    for count in [0, 1, 6, usize::MAX] {
        assert!(p.ready(160 * MS, count, DETACHED).is_none());
        assert!(p
            .released(160 * MS, 20 * MS, count, Start::Chained)
            .is_none());
    }
    assert!(p.released(u64::MAX, 20 * MS, 2, Start::Chained).is_none());
    assert!(p.released(0, u64::MAX, 2, Start::Chained).is_none());
}
