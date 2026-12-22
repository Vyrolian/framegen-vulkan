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
    const FRAME: i64 = 8_333_333;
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
        predictor.arrival(source, released, arrived, FRAME, held);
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
