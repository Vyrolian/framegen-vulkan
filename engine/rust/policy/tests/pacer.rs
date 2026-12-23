// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
mod common;

use fgvk_policy::{pacing::Pacer, source::RateChange};
use std::{fmt::Write, fs, path::Path};

const MS: u64 = 1_000_000;

#[derive(Clone, Copy)]
enum Route {
    /// Generation is off for this source.
    Skip,
    Spread,
    Capped,
}

struct Frame {
    now: u64,
    count: usize,
    cap: f64,
    preserve: bool,
    route: Route,
    prep: u64,
    cap_period: u64,
}

impl Frame {
    fn compare_row(&self, p: &mut Pacer, reset: bool, input: &mut String) -> String {
        let f = self;
        let (reset, preserve) = (u8::from(reset), u8::from(f.preserve));
        let (now, route, count, cap) = (f.now, f.route as u8, f.count, f.cap);
        writeln!(
            input,
            "{reset} {now} {route} {count} {cap} {preserve} {} {}",
            f.prep, f.cap_period
        )
        .unwrap();
        let change = if f.preserve {
            RateChange::PreservePhase
        } else {
            RateChange::Restart
        };
        let d = p.cap(now, cap, change);
        p.observe(now, !matches!(f.route, Route::Skip));
        let learned = p.learned_period_ns().unwrap_or(0);
        let mut result = format!("{} {} {learned}", d.return_ns, d.late_ns);
        let at = now + f.prep;
        let batch = match f.route {
            Route::Skip => {
                p.reset_outputs();
                None
            }
            Route::Spread => p.spread(at, f.cap_period, count),
            Route::Capped => p.capped(at, d.return_ns, cap * count as f64, count),
        };
        for t in batch.iter().flat_map(|batch| batch.targets()) {
            write!(result, " {t}").unwrap();
        }
        result
    }
}

#[test]
fn replay_cadence_and_batch_transitions() {
    let mut input = String::new();
    let mut results = Vec::new();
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
                    cap_period: if (128..250).contains(&index) {
                        0
                    } else {
                        20 * MS
                    },
                };
                results.push(frame.compare_row(&mut p, index == 0, &mut input));
            }
        }
    }
    let trace = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pacer.trace");
    fs::write(&trace, &input).unwrap();
    let output = common::reference("pacer")
        .stdin(fs::File::open(&trace).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success());
    let rows = String::from_utf8(output.stdout).unwrap();
    assert_eq!(rows.lines().count(), 3200);
    let batches = results.iter().filter(|r| r.split(' ').count() > 3).count();
    assert!(batches > 2000, "only {batches} rows have outputs");
    assert_eq!(results.len(), 3200);
    let expected = rows.lines().zip(input.lines()).enumerate();
    for (actual, (i, (expected, frame))) in results.iter().zip(expected) {
        assert_eq!(
            actual,
            expected,
            "{} row {}: {frame}",
            trace.display(),
            i + 1
        );
    }
}
