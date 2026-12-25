// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::latency::*;

/// What the C++ renderer answered, recorded before its removal at 817e76db.
const RECORDED: &str = include_str!("golden/latency.txt");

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
fn the_release_controller_matches_the_recorded_answers() {
    const FRAME: i64 = 16_666_667;
    let mut random = Random(0x5eed_1234_9876);
    let mut actual = Vec::new();
    let mut release = Release::default();
    for source in 1..4000u64 {
        let on = random.below(400) != 0;
        let lead = random.below(40_000_000) - 8_000_000;
        let interval = if random.below(300) == 0 { 0 } else { FRAME };
        actual.push(release.update(on, lead, interval));
        // The recording drew these for the predictor of that time.
        for _ in 0..4 {
            random.below(2);
        }
        if source > 3 && random.below(6) != 0 {
            random.below(2);
        }
    }
    let expected: Vec<i64> = RECORDED.lines().map(|l| l.parse().unwrap()).collect();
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
