// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::latency::*;
use std::{fmt::Write as _, io::Write as _, process::Stdio};
mod common;

struct Random(u64);
impl Random {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i64
    }
}

#[test]
fn cpp_release_controller_parity() {
    // Longer than every batch here. With a shorter one the C++ version
    // limits its correction too early.
    const FRAME: i64 = 16_666_667;
    let mut random = Random(0x5eed_1234_9876);
    let mut input = String::new();
    let mut actual = Vec::new();
    let mut release = Release::default();
    let mut predictor = Predictor::new(FRAME);
    let (mut end, mut arrived) = (1_000_000_000i64, 1_000_000_000i64);
    let mut reported = 0;
    for source in 1..4000u64 {
        let on = random.below(400) != 0;
        let lead = random.below(40_000_000) - 8_000_000;
        let interval = if random.below(300) == 0 { 0 } else { FRAME };
        writeln!(input, "r {} {lead} {interval} 0 0", u8::from(on)).unwrap();
        actual.push(release.update(on, lead, interval));

        let released = arrived + random.below(2_000_000);
        arrived = released + 2_000_000 + random.below(5_000_000);
        let held = random.below(5) != 0;
        writeln!(
            input,
            "a {source} {released} {arrived} {FRAME} {}",
            u8::from(held)
        )
        .unwrap();
        predictor.arrival(source, released, arrived, 0, FRAME, held);
        actual.push(0);
        // Batch ends lag by a few sources and sometimes skip some.
        end = end.max(arrived) + 6_000_000 + random.below(4_000_000);
        if source > 3 && random.below(6) != 0 {
            reported = source - random.below(3) as u64;
            writeln!(input, "e {reported} {end} {FRAME} 0 0").unwrap();
            predictor.batch_end(reported, end, FRAME);
            actual.push(0);
        }
        for ahead in [1, 2, 9] {
            writeln!(input, "p {} 0 0 0 0", reported + ahead).unwrap();
            actual.push(predictor.release(reported + ahead).unwrap_or(-1));
        }
    }
    let mut child = common::reference("latency")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()).unwrap());
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(output.status.success());
    let expected: Vec<i64> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| l.parse().unwrap())
        .collect();
    assert_eq!(expected.len(), actual.len());
    for (row, (e, a)) in expected.iter().zip(&actual).enumerate() {
        assert_eq!(e, a, "row {row}");
    }
}

/// How long the GPU still works on the batch before when a frame arrives, in
/// microseconds. The game waits until a frame `lag` presents older than its
/// latest is finished and released, and then needs 6 ms.
fn queued(batch: i64, lag: usize) -> i64 {
    const FRAME: i64 = 8_333_333;
    let mut predictor = Predictor::new(FRAME);
    let (mut arrivals, mut ends, mut holds) = (vec![0i64], vec![batch], vec![None; 1]);
    let mut worst = 0;
    for source in 1..600usize {
        let awaited = source.checked_sub(1 + lag);
        let hold = awaited.map_or(0, |i| ends[i].max(holds[i].unwrap_or(0)));
        let released = arrivals[source - 1].max(hold) + 1;
        let at = released + 6_000_000;
        let armed = holds[source - 1].is_some();
        predictor.arrival(source as u64, released, at, 0, FRAME, armed);
        if let Some(last) = ends.iter().rposition(|&end| end <= at) {
            predictor.batch_end(last as u64, ends[last], FRAME);
        }
        holds.push(predictor.release(source as u64 + 1));
        if source > 300 {
            worst = worst.max(ends[source - 1] - at);
        }
        ends.push(at.max(ends[source - 1]) + batch);
        arrivals.push(at);
    }
    worst / 1000
}

#[test]
fn a_slow_gpu_gets_no_queue_however_old_the_frame_that_the_game_waits_for() {
    // The cap is 120 FPS. The GPU makes 111, 83, 71, 50 and 33.
    for batch in [9, 12, 14, 20, 30] {
        for lag in 0..=2 {
            let left = queued(batch * 1_000_000, lag);
            assert!(left < 1000, "{batch} ms, {lag} older: {left} us");
        }
    }
}

#[test]
fn catch_up_leaves_three_intervals_for_the_release_wait() {
    assert_eq!(catch_up(0, 30, 10), None);
    assert_eq!(catch_up(0, 31, 10), Some(1));
    assert_eq!(catch_up(50, 31, 10), None);
    assert_eq!(catch_up(0, 31, 0), None);
}

#[test]
fn reflex_only_raises_an_active_limiter_to_the_cap() {
    let us = reflex_interval_us;
    assert_eq!(us(0, true, true, 120.0), 8334);
    assert_eq!(us(0, true, true, 100.0), 10_000);
    assert_eq!(us(20_000, true, true, 120.0), 20_000);
    assert_eq!(us(500, false, true, 120.0), 500);
    assert_eq!(us(500, true, false, 120.0), 500);
    assert_eq!(us(500, true, true, 0.0), 500);
    assert_eq!(us(0, true, true, 1e-6), u32::MAX);
}

/// The longest time from a frame's start to its hand-over, in microseconds.
/// The game needs 21 ms for it and starts frames ahead, when the present four
/// before finished. The GPU needs 15 ms. The driver has room for a little less
/// than one frame: it blocks the last submits until the GPU is 1 ms into the
/// frame itself, as in Cyberpunk 2077 below 70 FPS.
fn started_before(blocked_counts: bool) -> i64 {
    const FRAME: i64 = 8_333_333;
    const LAG: usize = 4;
    let (batch, cpu, room) = (15_000_000i64, 21_000_000i64, 1_000_000i64);
    let mut predictor = Predictor::new(FRAME);
    let (mut starts, mut arrivals) = (vec![0i64], vec![cpu]);
    let (mut ends, mut holds) = (vec![cpu + batch], vec![None; 1]);
    let (mut known, mut longest) = (0, 0);
    // The game starts frame n on the present LAG before it.
    let start =
        |n: usize, starts: &[i64], ends: &[i64], holds: &[Option<i64>]| match n.checked_sub(LAG) {
            Some(k) => ends[k]
                .max(starts[n - 1] + 1_000_000)
                .max(holds[k].unwrap_or(0)),
            None => starts[n - 1] + FRAME,
        };
    for n in 1..500usize {
        if starts.len() == n {
            starts.push(start(n, &starts, &ends, &holds));
        }
        let ready = (starts[n] + cpu).max(arrivals[n - 1] + 1);
        let at = ready.max(ends[n - 1] + room);
        while starts.len() < n + LAG && starts.len() >= LAG {
            starts.push(start(starts.len(), &starts, &ends, &holds));
        }
        let latest = starts.iter().filter(|&&s| s > arrivals[n - 1] && s <= at);
        if let Some(&released) = latest.max() {
            let blocked = if blocked_counts {
                0
            } else {
                (at - ready) as u64
            };
            let armed = holds[n - 1].is_some();
            predictor.arrival(n as u64, released, at, blocked, FRAME, armed);
        }
        if n > 400 {
            longest = longest.max(at - starts[n]);
        }
        arrivals.push(at);
        ends.push(at.max(ends[n - 1]) + batch);
        if let Some(last) = (known + 1..n).rev().find(|&i| ends[i] <= at) {
            known = last;
            predictor.batch_end(last as u64, ends[last], FRAME);
        }
        holds.push(predictor.release(n as u64 + 1));
    }
    longest / 1000
}

#[test]
fn a_game_that_the_driver_blocks_does_not_start_earlier_and_earlier() {
    let (counted, left_out) = (started_before(true), started_before(false));
    assert!(left_out < 24_000, "{left_out} us from start to hand-over");
    assert!(
        counted > left_out + 5_000,
        "{counted} us with the time counted"
    );
}
