// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Offline experiment for non-FIFO Target FPS with exact markers and no
//! base cap. Run with --stdin for recorded workloads, or without for a
//! deterministic synthetic sweep. See RENDERER-ARCHITECTURE.md.
mod model;
mod rules;
use model::{Run, Score};
use rules::{candidates, Rule};
use std::{
    io::{self, BufRead},
    thread,
};

fn synthetic(rates: &[u64], seed: u64) -> Vec<Run> {
    let mut runs = Vec::new();
    for &hz in rates {
        let step = 1_000_000_000 / hz;
        for kind in 0..4 {
            let mut state = seed ^ (hz << 8) ^ kind;
            let mut noise = |size| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 16) % size
            };
            let mut rows = Vec::new();
            for i in 0..768 {
                // Short handoffs, changing CPU cost, isolated stalls and
                // alternating costs. Sweep across the one and two slot edges.
                let handoff = match kind {
                    0 => 10_000 + noise(60_000),
                    1 => 90_000 + noise(130_000) + (i / 96 % 2) * 130_000,
                    2 => 110_000 + noise(100_000) + u64::from(noise(48) == 0) * 1_000_000,
                    _ => 30_000 + noise(50_000) + (i % 2) * 220_000,
                };
                let span = if i / 64 % 3 == 0 { 2 * step } else { step };
                let work = span - step / 8 + noise(step / 4);
                rows.push((work, handoff));
            }
            runs.push(Run::new(format!("synthetic-{hz}-{kind}"), hz, false, &rows));
        }
    }
    runs
}

fn read_runs(reader: impl BufRead, train: &mut Vec<Run>, check: &mut Vec<Run>) {
    let mut lines = reader.lines().map(Result::unwrap);
    while let Some(header) = lines.next() {
        let cols: Vec<_> = header.split_whitespace().collect();
        let [split, name, hz, count] = cols[..] else {
            panic!("expected split name hz count")
        };
        let rows: Vec<_> = (0..count.parse::<usize>().unwrap())
            .map(|_| {
                let line = lines.next().expect("incomplete trace");
                let mut fields = line.split_whitespace();
                let work = fields.next().expect("expected work_ns").parse().unwrap();
                let delay = fields.next().expect("expected handoff_ns").parse().unwrap();
                assert!(fields.next().is_none(), "unexpected timing column");
                (work, delay)
            })
            .collect();
        let run = Run::new(name.into(), hz.parse().unwrap(), true, &rows);
        match split {
            "train" => train.push(run),
            "check" => check.push(run),
            _ => panic!("expected train or check"),
        }
    }
}

struct Trial {
    rule: Rule,
    gain: f64,
    no_more_misses: bool,
    no_more_error: bool,
}

fn evaluate(rule: Rule, runs: &[Run], base: &[Score]) -> Trial {
    let mut result = Trial {
        rule,
        gain: 0.,
        no_more_misses: true,
        no_more_error: true,
    };
    for (run, b) in runs.iter().zip(base) {
        let s = run.play::<false>(rule);
        result.gain += s.fps() / b.fps() - 1.;
        result.no_more_misses &= s.outside <= b.outside && s.empty <= b.empty;
        result.no_more_error &= s.error <= b.error;
    }
    result
}

fn search(rules: &[Rule], runs: &[Run], base: &[Score]) -> Vec<Trial> {
    let workers = thread::available_parallelism().map_or(1, usize::from);
    thread::scope(|scope| {
        let jobs: Vec<_> = rules
            .chunks(rules.len().div_ceil(workers))
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|&r| evaluate(r, runs, base))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        jobs.into_iter()
            .flat_map(|job| job.join().unwrap())
            .collect()
    })
}

fn report(split: &str, runs: &[Run], base: &[Score], rule: Rule, detail: bool) {
    for measured in [true, false] {
        let mut count = 0;
        let mut total = Score::default();
        let mut faster = 0;
        let mut gain = 0.;
        let mut worst = f64::INFINITY;
        let mut errors = Vec::new();
        for (run, b) in runs
            .iter()
            .zip(base)
            .filter(|(r, _)| r.measured == measured)
        {
            let s = run.replay::<false>(rule, |error| errors.push(error));
            let change = 100. * (s.fps() / b.fps() - 1.);
            count += 1;
            faster += usize::from(s.elapsed < b.elapsed);
            worst = worst.min(change);
            gain += change;
            total.count += s.count;
            total.outside += s.outside;
            total.empty += s.empty;
            total.error += s.error;
            total.elapsed += s.elapsed;
            total.outputs += s.outputs;
            if detail {
                println!("run {} {} {rule} source={:.3} planned={:.3} outside={} empty={} mismatch_us={:.2}",
                    run.name,run.hz,s.fps(),s.outputs as f64*1e9/s.elapsed as f64,s.outside,s.empty,
                    s.error as f64/s.count as f64/1000.);
            }
        }
        if count > 0 {
            let kind = if measured { "capture" } else { "synthetic" };
            errors.sort_unstable();
            let q = |percent| errors[errors.len() * percent / 100] as f64 / 1000.;
            println!("{split} {kind} {rule} gain={:+.3}% worst={worst:+.3}% faster={faster}/{count} outside={}/{} empty={} mismatch_us={:.2} p50_us={:.2} p95_us={:.2} p99_us={:.2} source={:.3} planned={:.3}",
                gain/count as f64,total.outside,total.count,total.empty,total.error as f64/total.count as f64/1000.,
                q(50),q(95),q(99),total.fps(),total.outputs as f64*1e9/total.elapsed as f64);
        }
    }
}

fn main() {
    let mut train = synthetic(&[60, 120, 160, 240, 360], 17);
    let mut check = synthetic(&[75, 144, 165, 200, 300, 480], 83);
    let mut detail = false;
    let mut releases = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--stdin" => read_runs(io::stdin().lock(), &mut train, &mut check),
            "--detail" => detail = true,
            "--compare-releases" => releases = true,
            _ => panic!("usage: reflex-sweep [--stdin] [--detail] [--compare-releases]"),
        }
    }
    let baseline = |runs: &[Run]| {
        runs.iter()
            .map(|r| r.play::<true>(Rule::Current))
            .collect::<Vec<_>>()
    };
    if releases {
        train.extend(check);
        let base = baseline(&train);
        for rule in rules::RELEASES {
            report("all", &train, &base, rule, detail);
        }
        return;
    }
    let base = baseline(&train);
    let mut rules = candidates();
    let mut finalists = vec![
        Rule::Current,
        Rule::NoGrace,
        Rule::Four,
        Rule::Fixed100,
        Rule::Fraction(64),
        Rule::Fraction(128),
        Rule::Floor128,
        Rule::Previous(4),
        Rule::Budget {
            window: 2,
            estimate: rules::Estimate::Filtered,
            reserve: 8,
            share: 4,
            cap: 16,
            previous: 0,
        },
    ];
    for &rule in &finalists {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    let results = search(&rules, &train, &base);
    println!(
        "{} settings x {} training frames",
        results.len(),
        base.iter().map(|s| s.count).sum::<u64>()
    );
    for smooth in [true, false] {
        let passing = results
            .iter()
            .filter(|r| r.no_more_misses && (!smooth || r.no_more_error));
        let n = passing.clone().count();
        let best = passing.max_by(|a, b| a.gain.total_cmp(&b.gain)).unwrap();
        println!(
            "{} passing, best {} ({:+.3}% mean, require no more mismatch={smooth})",
            n,
            best.rule,
            100. * best.gain / train.len() as f64
        );
        if !finalists.contains(&best.rule) {
            finalists.push(best.rule);
        }
    }
    // Freeze selection before scoring the validation runs.
    let validation = baseline(&check);
    for rule in finalists {
        report("train", &train, &base, rule, detail);
        report("check", &check, &validation, rule, detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recordings_keep_their_own_history_and_split() {
        let (mut train, mut check) = (vec![], vec![]);
        let data=b"train first 160 2\n5700000 110000\n5600000 140000\ncheck second 240 1\n3810000 200000\n";
        read_runs(&data[..], &mut train, &mut check);
        assert_eq!((train.len(), check.len()), (1, 1));
        assert_eq!(train[0].play::<true>(Rule::Current).count, 2);
        assert_eq!(check[0].play::<true>(Rule::Current).count, 1);
        assert_eq!(check[0].hz, 240);
    }
}
