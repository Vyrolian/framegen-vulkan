// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
#[path = "../src/layer/swapchain/direct/slots.rs"]
mod slots;

use slots::{Last, Slots, MAX};
use std::time::{Duration, Instant};

#[test]
fn fifo_keeps_the_refresh_after_a_late_departure() {
    let start = Instant::now();
    let ms = |n| start + Duration::from_millis(n);
    let times = [start, ms(8), ms(16), ms(24), ms(32)];
    for (mut slots, expected) in [(Slots::fifo(times), ms(8)), (Slots::exact(times), ms(13))] {
        assert_eq!(slots.target(0, None), start);
        assert_eq!(slots.target(1, Some(ms(5))), expected);
    }
}

/// What the C++ renderer answered, recorded before its removal at 817e76db.
const RECORDED: &str = include_str!("golden/slots.txt");

/// The output before left right at its slot.
fn on_time(at: Instant) -> Option<Last> {
    Some(Last { slot: at, left: at })
}

#[test]
fn manual_midpoint_and_early_smoothing_respect_the_original_bounds() {
    use fgvk_policy::tuning::{Rule, Rules};
    let now = Instant::now();
    let plan = [1, 5, 9, 13, 17].map(|ms| now + Duration::from_millis(ms));
    let mut rules = Rules::default();
    rules.set(Rule::Smooth, 0);
    rules.set(Rule::PerImage, 0);
    rules.set(Rule::CenterLimit, 8);
    rules.set(Rule::CenterStrength, 20);
    let mut off = Slots::tuned(plan, 4, true, on_time(now), true, &rules);
    let mut corrected = Slots::tuned(plan, 4, true, on_time(now), true, &rules);
    corrected.adjust_center(3, 500_000, &rules);
    assert_eq!(
        corrected.target(0, None) - off.target(0, None),
        Duration::from_micros(125)
    );
    assert_eq!(corrected.last(4), now + Duration::from_millis(13));
    let mut normal = Slots::tuned(plan, 4, true, on_time(now), true, &Rules::default());
    normal.adjust_center(3, 0, &Rules::default());
    assert!(normal.last(4) > off.last(4));
}

#[test]
fn a_late_generated_image_keeps_the_next_real_and_batch_on_schedule() {
    use fgvk_policy::{
        resample::{Batch, Display, Ready, Tail},
        Plan, Time,
    };
    const STEP: u64 = 6_250_000;
    const FIRST: u64 = 1_000_000;
    const LATE: u64 = 1_750_000;
    let start = Instant::now();
    let instant = |t: Time| start + Duration::from_nanos(t.ns());
    for (count, delayed) in [(3, 1), (4, 2), (5, 1), (5, 2), (5, 3)] {
        for exact in [false, true] {
            let batch = Batch {
                samples: Plan::fixed(count - 1).unwrap(),
                real: true,
                exact,
                span_ns: count as u64 * STEP,
                step_ns: STEP,
                ..Default::default()
            };
            let mut display = Display::default();
            let mut previous = None;
            // Run past several of the longest spare-time windows. At 3×
            // G1 finishes at +1 ms and G2 at +9 ms. The real is on time.
            for frame in 0..512 {
                let arrival = Time::from_ns(1_000_000_000 + frame * batch.span_ns);
                let first = arrival + FIRST;
                let ready = Ready {
                    arrival,
                    now: first,
                    finished: Some(first),
                    fifo: false,
                };
                let times = display.times(ready, &batch);
                let mut slots = Slots::exact(times.map(instant));
                let mut tail = Tail::default();
                let mut sent = first;
                for (i, &due) in times.iter().enumerate().take(count) {
                    let slot = slots.target(i, previous);
                    let mut at = slot;
                    if i == delayed {
                        let signal = first + i as u64 * STEP + LATE;
                        tail.observe(due, signal);
                        at = at.max(instant(signal));
                    }
                    let delay = if i == delayed { LATE } else { 0 };
                    assert_eq!(at, instant(first + i as u64 * STEP + delay));
                    previous = Some(at);
                    sent = Time::from_ns(at.duration_since(start).as_nanos() as u64);
                }
                display.sent_with_tail(sent, STEP, tail);
            }
        }
    }
}

#[test]
fn direct_four_shares_the_saved_time_and_never_anticipates_the_first_image() {
    let last = Instant::now();
    let at = |us| last + Duration::from_micros(us);
    for (ready, expected) in [
        (0, [3250, 6500, 9750, 13000]),
        (2000, [3875, 7750, 11625, 15500]),
        (4000, [4000, 8000, 12000, 16000]),
        (6000, [6000, 10000, 14000, 18000]),
    ] {
        let plan = std::array::from_fn(|i| at(ready + i as u64 * 4000));
        let mut slots = Slots::from_first(plan, 4, on_time(last));
        assert_eq!(slots.last(4), at(expected[3]));
        let mut left = last;
        for (i, time) in expected.into_iter().enumerate() {
            left = slots.target(i, Some(left));
            assert_eq!(left, at(time));
        }
    }
}

#[test]
fn first_image_spacing_uses_the_actual_number_of_outputs() {
    let start = Instant::now();
    let ns = |n| start + Duration::from_nanos(n);
    let times = std::array::from_fn(|i| ns(2_000_000 + i as u64 * 4_000_000));
    // At 3× the two integer divisions leave two nanoseconds on the first gap.
    for (count, first, step) in [
        (3, 3_833_331, 3_833_333),
        (4, 3_875_000, 3_875_000),
        (5, 3_900_000, 3_900_000),
    ] {
        let mut slots = Slots::from_first(times, count, on_time(start));
        let mut previous = start;
        for i in 0..count {
            previous = slots.target(i, Some(previous));
            assert_eq!(previous, ns(first + step * i as u64));
        }
        assert_eq!(slots.last(count), previous);
    }
}

#[test]
fn a_slightly_early_direct_image_waits_for_its_corrected_slot() {
    let start = Instant::now();
    let at = |ns| start + Duration::from_nanos(ns);
    let plan = std::array::from_fn(|i| at(3_000_000 + i as u64 * 4_000_000));
    let mut slots = Slots::from_first(plan, 4, on_time(start));
    assert_eq!(slots.target(0, Some(start)), at(3_984_375));
    assert_eq!(slots.last(4), at(15_937_500));
    // A longer real present call adds a separate correction to generated
    // slots only, bounded by 1/16 of the normal 4 ms interval.
    for (later, shift) in [(50_000, 50_000), (500_000, 250_000)] {
        let mut slots = Slots::from_first(plan, 4, on_time(start));
        slots.center(3, later);
        let mut left = start;
        for i in 0..4 {
            left = slots.target(i, Some(left));
            let extra = if i < 3 { shift } else { 0 };
            assert_eq!(left, at((i as u64 + 1) * 3_984_375 + extra));
        }
    }
}

#[test]
fn a_timed_out_tail_keeps_the_real_slot_and_application_floor() {
    let start = Instant::now();
    let ms = |n| start + Duration::from_millis(n);
    for last in 0..=1 {
        let mut slots =
            Slots::from_first([ms(4), ms(8), ms(12), ms(16), ms(20)], 4, on_time(start));
        slots.hold(ms(6));
        assert_eq!(slots.last(4), ms(18));
        let mut previous = start;
        for i in 0..=last {
            previous = slots.target(i, Some(previous));
        }
        assert_eq!(slots.target(3, Some(previous)), ms(18));
    }
}

#[test]
fn early_slots_share_the_window_and_late_slots_keep_their_spacing() {
    let last = Instant::now();
    let ms = Duration::from_millis;
    let plan = |first: u64| std::array::from_fn(|i| last + ms(first + i as u64 * 8));
    let mut early = Slots::new(plan(2), 3, true, on_time(last));
    let half = |n: u64| last + ms(n) / 2;
    // Its real frame is due 6 ms early. A quarter of the interval is over, so
    // it waits a quarter of that.
    assert_eq!(early.last(3), half(39));
    assert_eq!(
        std::array::from_fn(|i| early.target(i, None)),
        [half(13), half(26), half(39)]
    );
    assert_eq!(early.target(2, Some(last + ms(18))), last + ms(20));
    let mut guarded = Slots::new(plan(0), 2, true, on_time(last));
    assert_eq!(
        std::array::from_fn(|i| guarded.target(i, None)),
        [last + ms(5), last + ms(10)]
    );
    for count in 2..=MAX {
        for (times, jit) in [(plan(10), true), (plan(4), false)] {
            let mut slots = Slots::new(times, count, jit, on_time(last));
            for (index, expected) in times.into_iter().take(count).enumerate() {
                assert_eq!(slots.target(index, None), expected);
            }
        }
    }
    let mut warmup = Slots::new([last; MAX], 1, true, on_time(last));
    assert_eq!(warmup.target(0, Some(last)), last);
}

#[test]
fn a_little_early_waits_and_a_queue_drains() {
    let last = Instant::now();
    let us = Duration::from_micros;
    for (over, real) in [
        (8000, 16_000),
        (7600, 15_980),
        (6000, 15_500),
        (4000, 14_000),
        (2000, 11_500),
        (0, 10_000),
    ] {
        let plan = std::array::from_fn(|i| last + us(over + i as u64 * 8000));
        let mut slots = Slots::new(plan, 2, true, on_time(last));
        assert_eq!(slots.target(0, Some(last)), last + us(real) / 2);
        assert_eq!(slots.last(2), last + us(real), "{over}");
    }
}

/// The GPU finishes every 12 ms, and each output leaves 0.14 ms after its slot.
#[test]
fn outputs_that_leave_a_moment_late_do_not_add_up() {
    let start = Instant::now();
    let us = Duration::from_micros;
    let mut last = Last {
        slot: start,
        left: start + us(140),
    };
    for frame in 0..500 {
        // Later than its slot at first, then as regular as the GPU.
        let done = start + us(6300 + frame * 12_000);
        let plan = std::array::from_fn(|i| done + us(i as u64 * 6000));
        let mut slots = Slots::new(plan, 2, true, Some(last));
        let first = slots.target(0, Some(last.left));
        assert_eq!(first, done, "{frame}");
        let slot = slots.target(1, Some(first + us(140)));
        assert_eq!(slot, first + us(6000), "{frame}");
        last = Last {
            slot,
            left: slot + us(140),
        };
    }
}

#[test]
fn an_output_that_left_far_too_late_moves_the_next_batch() {
    let slot = Instant::now();
    let us = Duration::from_micros;
    for (late, done, due) in [
        // Up to half of the spacing, the slot counts, but the next output
        // keeps a quarter of the spacing to the one that left.
        (3000, 6000, 6000),
        (3000, 1000, 4500),
        // Beyond that, the time at which it left.
        (3001, 9001, 9001),
        (4000, 9000, 9916),
    ] {
        let left = slot + us(late);
        let plan = std::array::from_fn(|i| slot + us(done + i as u64 * 6000));
        let mut slots = Slots::new(plan, 2, true, Some(Last { slot, left }));
        let first = slots.target(0, Some(left));
        assert_eq!((first - slot).as_micros(), due, "{late} {done}");
        assert!(slots.target(1, Some(first)) >= first + us(1500));
    }
}

/// Real outputs leave later than generated ones, or the other way round.
#[test]
fn a_generated_output_moves_so_that_it_leaves_in_the_middle() {
    let last = Instant::now();
    let us = |n: i64| last + Duration::from_micros(n as u64);
    // The outputs are 6 ms apart. The batch is finished at `done`.
    let after = |left: i64, done: i64, later: i64| {
        let plan = std::array::from_fn(|i| us(done + i as i64 * 6000));
        let (slot, left) = (last, us(left));
        let mut slots = Slots::new(plan, 2, true, Some(Last { slot, left }));
        slots.center(1, later * 1000);
        let first = slots.target(0, Some(left));
        [first, slots.target(1, Some(first))].map(|at| (at - last).as_micros() as i64)
    };
    let slots = |done, later| after(0, done, later);
    let [first, real] = slots(4000, 0);
    for (later, moved) in [
        (30, 30),
        (-30, -30),
        // At most a sixteenth of the spacing.
        (4000, 375),
        (-4000, -375),
    ] {
        assert_eq!(slots(4000, later), [first + moved, real], "{later}");
    }
    // Not before it is finished.
    assert!(slots(5800, 0)[0] > 5800);
    assert_eq!(slots(5800, -4000)[0], 5800);
    // Not closer than a quarter of the spacing to the last one that left.
    assert!(after(2900, 1900, 0)[0] > 4400);
    assert_eq!(after(2900, 1900, -4000)[0], 4400);
    // A late batch stays where it is.
    assert_eq!(slots(7000, 30), slots(7000, 0));
}

#[test]
fn ordinary_copy_slots_rephase_only_beyond_half_an_interval() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    let plan = std::array::from_fn(|i| at(i as u64 * 8));
    let mut slots = Slots::new(plan, MAX, true, None);
    assert_eq!(slots.target(0, None), t);
    assert_eq!(slots.target(1, Some(at(4))), at(8));
    assert_eq!(slots.target(2, Some(at(13))), at(21));
    assert_eq!(slots.target(3, Some(at(22))), at(30));
    assert_eq!(slots.target(4, Some(at(30))), at(38));
}

#[test]
fn a_limit_pulls_late_slots_in_but_keeps_them_apart() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    let plan = std::array::from_fn(|i| at(i as u64 * 8));
    let mut slots = Slots::new(plan, 3, true, None).within(Some(at(12)));
    assert_eq!(slots.target(0, None), t);
    assert_eq!(slots.target(1, Some(t)), at(8));
    assert_eq!(slots.target(2, Some(at(8))), at(12));
    // An output that left late still gets its quarter of the spacing.
    assert_eq!(slots.target(2, Some(at(15))), at(17));
}

#[test]
fn cap_grid_does_not_take_the_just_in_time_guard() {
    let t = Instant::now();
    let plan = std::array::from_fn(|i| t + Duration::from_millis(i as u64 * 8));
    let mut slots = Slots::new(plan, 2, false, on_time(t));
    assert_eq!(slots.target(0, Some(t)), t);
}

#[test]
fn ordinary_delivery_matches_the_recorded_deadlines_and_copy_floor() {
    let t = Instant::now();
    assert_eq!(RECORDED.lines().count(), 512);
    for row in RECORDED.lines() {
        let mut times = row
            .split_whitespace()
            .map(|s| Duration::from_nanos(s.parse().unwrap()));
        let step = times.next().unwrap();
        let plan = std::array::from_fn(|i| t + step * i as u32);
        let mut slots = Slots::new(plan, MAX, true, None);
        assert_eq!(slots.target(0, None), t);
        for i in 1..MAX {
            let started = t + times.next().unwrap();
            let scheduled = t + times.next().unwrap();
            assert_eq!(
                slots.target(i, Some(started)),
                scheduled,
                "slot {i} in {row}"
            );
        }
        assert!(times.next().is_none());
    }
}

#[test]
fn exact_slots_only_move_after_a_late_output() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    // Spacing may shrink within a batch.
    let plan = [at(0), at(8), at(15), at(22), at(29)];
    let mut slots = Slots::exact(plan);
    for (index, expected) in plan.into_iter().enumerate() {
        assert_eq!(
            slots.target(index, index.checked_sub(1).map(|i| plan[i])),
            expected
        );
    }
    let mut slots = Slots::exact(plan);
    assert_eq!(slots.target(0, None), at(0));
    assert_eq!(slots.target(1, Some(at(6))), at(14));
}

#[test]
fn a_floor_moves_every_output_by_the_same_time() {
    let t = Instant::now();
    let at = |ms| t + Duration::from_millis(ms);
    let plan = [at(10), at(18), at(26), at(34), at(42)];
    let mut slots = Slots::exact(plan);
    slots.hold(at(9));
    assert_eq!((slots.floor(0), slots.target(0, None)), (None, at(10)));
    let mut slots = Slots::exact(plan);
    slots.hold(at(15));
    assert_eq!(slots.last(2), at(23));
    for (index, planned) in plan.into_iter().enumerate() {
        let moved = planned + Duration::from_millis(5);
        assert_eq!(slots.floor(index), Some(moved));
        assert_eq!(slots.target(index, None), moved);
    }
}
