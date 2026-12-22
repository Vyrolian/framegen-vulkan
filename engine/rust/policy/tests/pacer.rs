// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
mod common;

use fgvk_policy::pacing::*;
use fgvk_policy::source::RateChange;
use std::{fmt::Write, fs, path::Path};

const MS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug)]
enum Route {
    Skip,
    Sync,
    Detached,
    Released,
    Fixed,
    DetachedFixed,
    Target,
}

struct Frame {
    now: u64,
    observe: Observation,
    count: usize,
    cap: f64,
    preserve: bool,
    route: Route,
    output_hz: f64,
    prep: u64,
    released_period: u64,
    jit: bool,
    wait: u64,
    join: u64,
    completion: u64,
    drift: u64,
    shift: u64,
}

impl Frame {
    fn compare_row(&self, p: &mut Pacer, reset: bool, input: &mut String) -> String {
        let observation = match self.observe {
            Observation::Inactive => 0,
            Observation::Direct { .. } => 1,
            Observation::Released => 2,
        };
        writeln!(
            input,
            "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
            u8::from(reset),
            self.now,
            observation,
            self.count,
            self.cap,
            u8::from(self.preserve),
            self.route as u8,
            self.output_hz,
            self.prep,
            self.released_period,
            u8::from(self.jit),
            self.wait,
            self.join,
            self.completion,
            self.drift,
            self.shift
        )
        .unwrap();
        let change = if self.preserve {
            RateChange::PreservePhase
        } else {
            RateChange::Restart
        };
        let d = p.cap(self.now, self.cap, change);
        p.acquire_wait(self.join);
        p.completion_wait(self.completion);
        p.observe(self.now, self.observe);
        let at = self.now + self.prep;
        let start = if self.jit {
            Start::JustInTime
        } else {
            Start::Chained
        };
        let delivery = match self.route {
            Route::Detached | Route::DetachedFixed | Route::Released => Delivery::Detached(start),
            _ => Delivery::Synchronous,
        };
        let mut result = format!(
            "{} {} {} {} {}",
            d.return_ns,
            d.late_ns,
            p.learned_period_ns().unwrap_or(0),
            p.readiness_ns(at, self.count, Delivery::Synchronous),
            p.readiness_ns(at, self.count, Delivery::Detached(start))
        );
        let batch = match self.route {
            Route::Skip => {
                p.reset_outputs();
                None
            }
            Route::Sync | Route::Detached => p.ready(at, self.count, delivery),
            Route::Released => p.released(at, self.released_period, self.count, start),
            Route::Fixed => p.capped(at, d.return_ns, self.output_hz, self.count, CapMode::Fixed),
            Route::DetachedFixed => p.capped(
                at,
                d.return_ns,
                self.output_hz,
                self.count,
                CapMode::DetachedFixed,
            ),
            Route::Target => p.capped(at, d.return_ns, self.output_hz, self.count, CapMode::Target),
        };
        if let Some(batch) = &batch {
            write!(result, " {}", batch.interval_ns()).unwrap();
            for t in batch.targets() {
                write!(result, " {t}").unwrap();
            }
            p.complete(batch.real_ns() + self.drift, self.shift as i64);
        }
        p.output_wait(self.wait, batch.map(|_| delivery));
        result
    }
}

#[test]
fn replay_cadence_and_batch_transitions() {
    let mut input = String::new();
    let mut results = Vec::new();
    for outputs in 2..=5 {
        for route in [
            Route::Sync,
            Route::Detached,
            Route::Released,
            Route::Fixed,
            Route::DetachedFixed,
            Route::Target,
        ] {
            let mut p = Pacer::default();
            let mut now = 20_000 * MS;
            for index in 0..400 {
                let count = match index {
                    290..=319 => index % 7,
                    375..=389 => 2 + index % 4,
                    _ => outputs,
                };
                let current = match index {
                    220..=239 => Route::Released,
                    240..=263 => Route::DetachedFixed,
                    264..=289 => Route::Detached,
                    339..=341 => Route::Skip,
                    _ => route,
                };
                let observe = match current {
                    Route::Released => Observation::Released,
                    Route::Skip => Observation::Inactive,
                    _ => Observation::Direct { outputs: count },
                };
                let cap = match current {
                    Route::DetachedFixed | Route::Fixed | Route::Target => match index {
                        64..=99 => 59.94,
                        100..=124 => 60.,
                        125..=158 => 0.,
                        _ => 50.,
                    },
                    _ => 0.,
                };
                let elapsed = match index {
                    0..=19 | 105..=130 | 220..=289 => 20 * MS,
                    20..=39 => 18 * MS,
                    40..=59 => 12 * MS,
                    60..=79 => 24 * MS,
                    80..=103 => 40 * MS,
                    135 => 250 * MS,
                    155 => 250 * MS + 1,
                    164 => 0,
                    165..=186 => {
                        if index % 4 == 0 {
                            77 * MS
                        } else {
                            MS
                        }
                    }
                    187..=202 => 32 * MS,
                    _ => 20 * MS + ((index * 1031 % 293) as u64) * 1000 - 150_000,
                };
                now += elapsed;
                let frame = Frame {
                    now,
                    observe,
                    count,
                    route: current,
                    cap,
                    preserve: index < 110,
                    output_hz: if matches!(current, Route::Target) {
                        90.
                    } else {
                        cap * count as f64
                    },
                    prep: match index % 53 {
                        24 => 50 * MS,
                        39 => 10 * MS,
                        _ => MS / 2,
                    },
                    released_period: if !(128..250).contains(&index) {
                        20 * MS
                    } else {
                        0
                    },
                    jit: index % 17 == 5 || (165..=203).contains(&index),
                    wait: if index < 10 {
                        0
                    } else {
                        MS * (index as u64 % 5)
                    },
                    join: if (30..=55).contains(&index) || index % 13 == 1 {
                        3 * MS
                    } else {
                        0
                    },
                    completion: if index % 19 == 7 { 2 * MS } else { 0 },
                    drift: if index % 47 == 16 { 13 * MS } else { 200_000 },
                    shift: if index % 23 == 6 { 2 * MS } else { 0 },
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
    assert_eq!(rows.lines().count(), 9600);
    assert_eq!(results.len(), 9600);
    for (i, ((actual, expected), frame)) in results
        .iter()
        .zip(rows.lines())
        .zip(input.lines())
        .enumerate()
    {
        assert_eq!(
            actual,
            expected,
            "{} row {}: {frame}",
            trace.display(),
            i + 1
        );
    }
}
