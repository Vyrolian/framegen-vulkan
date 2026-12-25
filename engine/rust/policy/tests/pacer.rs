// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
use fgvk_policy::{pacing::Pacer, source::RateChange};
use std::fmt::Write;

/// What the C++ renderer answered, recorded before its removal at 817e76db.
const RECORDED: &str = include_str!("golden/pacer.txt");
const MS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug)]
enum Route {
    /// Generation is off for this source.
    Skip,
    Spread,
    Capped,
}

#[derive(Debug)]
struct Frame {
    now: u64,
    count: usize,
    cap: f64,
    preserve: bool,
    route: Route,
    prep: u64,
}

impl Frame {
    fn play(&self, p: &mut Pacer) -> String {
        let f = self;
        let (now, count, cap) = (f.now, f.count, f.cap);
        let change = if f.preserve {
            RateChange::PreservePhase
        } else {
            RateChange::Restart
        };
        let d = p.cap(now, cap, change);
        let mut result = format!("{} {}", d.return_ns, d.late_ns);
        let at = now + f.prep;
        let batch = match f.route {
            Route::Skip | Route::Spread => {
                p.reset_outputs();
                None
            }
            Route::Capped => p.capped(at, d.return_ns, cap * count as f64, count),
        };
        for t in batch.iter().flat_map(|batch| batch.targets()) {
            write!(result, " {t}").unwrap();
        }
        result
    }
}

#[test]
fn cadence_and_batch_transitions_match_the_recorded_answers() {
    assert_eq!(RECORDED.lines().count(), 3200);
    let mut rows = RECORDED.lines();
    let mut batches = 0;
    for outputs in 2..=5 {
        for route in [Route::Spread, Route::Capped] {
            let mut p = Pacer::default();
            let mut now = 20_000 * MS;
            for index in 0..400 {
                let count = match index {
                    290..=319 => index % 7,
                    375..=389 => 2 + index % 4,
                    _ => outputs,
                };
                let route = match index {
                    220..=239 => Route::Spread,
                    240..=263 => Route::Capped,
                    339..=341 => Route::Skip,
                    _ => route,
                };
                let cap = match (route, index) {
                    (Route::Capped, 64..=99) => 59.94,
                    (Route::Capped, 100..=124) => 60.,
                    (Route::Capped, 125..=158) => 0.,
                    (Route::Capped, _) => 50.,
                    _ => 0.,
                };
                now += match index {
                    0..=19 | 105..=130 | 220..=289 => 20 * MS,
                    20..=39 => 18 * MS,
                    40..=59 => 12 * MS,
                    60..=79 => 24 * MS,
                    80..=103 => 40 * MS,
                    135 => 250 * MS,
                    155 => 250 * MS + 1,
                    164 => 0,
                    165..=186 if index % 4 == 0 => 77 * MS,
                    165..=186 => MS,
                    187..=202 => 32 * MS,
                    _ => 20 * MS + ((index * 1031 % 293) as u64) * 1000 - 150_000,
                };
                let frame = Frame {
                    now,
                    count,
                    route,
                    cap,
                    preserve: index < 110,
                    prep: match index % 53 {
                        24 => 50 * MS,
                        39 => 10 * MS,
                        _ => MS / 2,
                    },
                };
                let actual = frame.play(&mut p);
                batches += usize::from(actual.split(' ').count() > 2);
                // The third column is the period that it learned, and spread
                // outputs were its own as well. Both are now in `steady`.
                let row = rows.next().unwrap().split(' ').enumerate();
                let kept = match route {
                    Route::Capped => usize::MAX,
                    _ => 2,
                };
                let expected: Vec<_> = row
                    .filter(|&(i, _)| i != 2 && i < kept)
                    .map(|(_, value)| value)
                    .collect();
                assert_eq!(
                    actual,
                    expected.join(" "),
                    "{outputs} outputs, frame {index}: {frame:?}"
                );
            }
        }
    }
    assert!(batches > 1000, "only {batches} rows have outputs");
}
