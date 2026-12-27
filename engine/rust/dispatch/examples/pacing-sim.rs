// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! CPU-only full-queue experiment. See pacing-sim/README.md for the assumptions.
#[path = "pacing-sim/model.rs"]
mod model;
#[path = "pacing-sim/pattern.rs"]
mod pattern;
#[path = "pacing-sim/trace.rs"]
mod trace;

use model::{Case, Clock};
use std::{
    env,
    fs::File,
    io::{self, BufReader},
    path::PathBuf,
    process::ExitCode,
};
use trace::Output;

const SECOND: u64 = 1_000_000_000;
const MS: f64 = 1_000_000.;
const HELP: &str = "\
Usage: pacing-sim [OPTIONS] [RUST-PACING-LOG|-]
  --hz N            Maximum refresh rate (170)
  --depth N         Outstanding FIFO outputs (4)
  --dispatch-us N   Offset of the pre-update check (150)
  --initial-ms N    Starting projected gap (11.4)
  --floor-ms N      Long-term projected gap (3.9)
  --frames N        Synthetic output count (1100)
  --context N       Log context (default busiest)
  --start S         First shown time in seconds from log origin
  --end S           Exclusive upper bound in seconds
  --fit N           Fit only the first N observed intervals (default 0)
  --csv             Emit per-output intervals in microseconds
This model assumes a full 2x FIFO. No display, Vulkan device or game is used.";

struct Options {
    clock: Clock,
    frames: usize,
    path: Option<PathBuf>,
    context: Option<u64>,
    start: u64,
    end: u64,
    fit: usize,
    csv: bool,
}

fn options() -> Result<Options, String> {
    let mut opt = Options {
        clock: Clock {
            hz: 170.,
            depth: 4,
            dispatch: 150_000,
            initial: 11_400_000,
            floor: 3_900_000,
        },
        frames: 1100,
        path: None,
        context: None,
        start: 0,
        end: u64::MAX,
        fit: 0,
        csv: false,
    };
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let name = arg.to_string_lossy();
        let mut number = || {
            args.next()
                .and_then(|v| v.to_str()?.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.)
                .ok_or_else(|| format!("{name} needs a nonnegative number"))
        };
        let mut integer = || {
            number().and_then(|v| {
                if v.fract() == 0. && v < usize::MAX as f64 {
                    Ok(v as usize)
                } else {
                    Err(format!("{name} needs an integer"))
                }
            })
        };
        match name.as_ref() {
            "--hz" => opt.clock.hz = number()?,
            "--depth" => opt.clock.depth = integer()?,
            "--dispatch-us" => opt.clock.dispatch = (number()? * 1000.).round() as u64,
            "--initial-ms" => opt.clock.initial = (number()? * MS).round() as u64,
            "--floor-ms" => opt.clock.floor = (number()? * MS).round() as u64,
            "--frames" => opt.frames = integer()?,
            "--start" => opt.start = (number()? * SECOND as f64).round() as u64,
            "--end" => opt.end = (number()? * SECOND as f64).round() as u64,
            "--context" => opt.context = Some(integer()? as u64),
            "--fit" => opt.fit = integer()?,
            "--csv" => opt.csv = true,
            "-h" | "--help" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            _ if opt.path.is_none() && (name == "-" || !name.starts_with('-')) => {
                opt.path = Some(arg.into())
            }
            _ => return Err(format!("unexpected argument {name}\n{HELP}")),
        }
    }
    if !(20.0..=1000.0).contains(&opt.clock.hz)
        || !(1..=64).contains(&opt.clock.depth)
        || !(8..=2_000_000).contains(&opt.frames)
        || opt.clock.dispatch >= opt.clock.period()
        || opt.clock.floor > opt.clock.initial
        || opt.clock.initial > SECOND
        || opt.start >= opt.end
    {
        return Err("invalid rate, queue depth, duration or range; see --help".into());
    }
    if opt.path.is_none()
        && (opt.fit != 0 || opt.context.is_some() || opt.start != 0 || opt.end != u64::MAX)
    {
        return Err("context, window and training options require a log".into());
    }
    Ok(opt)
}

fn percentile(mut samples: Vec<u64>, fraction: f64) -> f64 {
    if samples.is_empty() {
        return f64::NAN;
    }
    samples.sort_unstable();
    let i = (samples.len() - 1) as f64 * fraction;
    let a = samples[i.floor() as usize] as f64;
    let b = samples[i.ceil() as usize] as f64;
    (a + (b - a) * i.fract()) / MS
}

fn report(name: &str, times: &[u64], first_real: usize, period: u64) {
    let real: Vec<_> = times.iter().copied().skip(first_real).step_by(2).collect();
    let gaps: Vec<_> = real.windows(2).map(|w| w[1] - w[0]).collect();
    let changes = gaps.windows(2).map(|w| w[0].abs_diff(w[1])).collect();
    let errors = times[first_real..]
        .windows(3)
        .step_by(2)
        .map(|w| (w[1] - w[0]).abs_diff(w[2] - w[1]) / 2)
        .collect();
    let rate = |v: &[u64]| (v.len() - 1) as f64 * SECOND as f64 / (v[v.len() - 1] - v[0]) as f64;
    let short = times
        .windows(2)
        .filter(|w| pattern::short(w[1] - w[0], period))
        .count();
    println!(
        "{name:<16} {:>7.2} {:>8.2} {:>9.3} {:>10.3} {short:>7}   {}",
        rate(&real),
        rate(times),
        percentile(errors, 0.95),
        percentile(changes, 0.95),
        pattern::detect(times, period)
    );
}

// Keep the full ordinal sequence. Silently stitching across a discard, warmup
// frame or a different multiplier would manufacture a change in cadence.
fn window<'a>(input: &'a trace::Trace, opt: &Options) -> Result<&'a [Output], String> {
    let selected = |o: &Output| {
        o.shown
            .and_then(|t| t.checked_sub(input.origin))
            .is_some_and(|t| (opt.start..opt.end).contains(&t))
    };
    let all = &input.outputs;
    let first = all
        .iter()
        .position(selected)
        .ok_or("no shown outputs in window")?;
    let last = all.iter().rposition(selected).unwrap();
    let data = &all[first..=last];
    if data
        .iter()
        .any(|o| !selected(o) || o.shown.unwrap() < o.arrival)
        || data.windows(2).any(|w| {
            w[0].ordinal.checked_add(1) != Some(w[1].ordinal)
                || w[1].shown <= w[0].shown
                || w[0].generated == w[1].generated
                || (w[0].generated && w[0].source != w[1].source)
        })
    {
        return Err(
            "select a continuous 2x window with ordered feedback using --start and --end".into(),
        );
    }
    Ok(data)
}

fn elapsed(start: u64, end: u64) -> Option<u64> {
    if start == 0 {
        return None;
    }
    end.checked_sub(start)
}

fn present_lateness(output: &Output) -> Option<u64> {
    elapsed(output.scheduled, output.present)
}

#[test]
fn copy_before_the_slot_still_records_present_lateness() {
    let mut output = Output {
        scheduled: 100,
        begin: 60,
        submit: 70,
        present: 102,
        ..Output::default()
    };
    assert_eq!(present_lateness(&output), Some(2));
    output.present = 99;
    assert_eq!(present_lateness(&output), None);
    output.scheduled = 0;
    assert_eq!(present_lateness(&output), None);
    assert_eq!(elapsed(0, 60), None);
    assert_eq!(elapsed(60, 0), None);
    assert_eq!(elapsed(60, 60), Some(0));
}

fn diagnostics(data: &[Output], depth: usize) {
    let real = data.iter().filter(|o| !o.generated);
    let latency = real.clone().map(|o| o.shown.unwrap() - o.arrival).collect();
    let ready = real
        .filter_map(|o| o.ready?.checked_sub(o.arrival))
        .collect();
    let pending = data
        .windows(depth + 1)
        .filter(|w| {
            w[0].shown.unwrap() <= w[depth].returned && w[depth].returned < w[1].shown.unwrap()
        })
        .count();
    // The three-slot renderer reuses a copy slot only after its fence signals.
    let early = data
        .windows(5)
        .filter(|w| {
            let prev = w[0].shown.unwrap();
            w[1].returned <= prev && w[4].begin != 0 && w[4].begin <= prev
        })
        .count();
    println!(
        "Actual real arrival-to-screen median {:.3} ms, batch-ready median {:.3} ms",
        percentile(latency, 0.5),
        percentile(ready, 0.5)
    );
    println!("{} outstanding incl. new output at {}/{} present returns; ready by prior flip for {}/{} checkable copies",
        depth, pending, data.len().saturating_sub(depth), early, data.len().saturating_sub(4));
    let samples =
        |f: fn(&Output) -> Option<u64>| percentile(data.iter().filter_map(f).collect(), 0.95);
    println!("Measured p95 (ms) present lateness {:.3}, acquire {:.3}, submit to present {:.3}, GPU copy {:.3}",
        samples(present_lateness), samples(|o| elapsed(o.begin, o.acquire)),
        samples(|o| elapsed(o.submit, o.present)), samples(|o| o.gpu));
}

fn run(mut opt: Options) -> Result<(), String> {
    let mut actual = Vec::new();
    let mut first_real = 0;
    if let Some(path) = &opt.path {
        let log = if path.as_os_str() == "-" {
            trace::read(io::stdin().lock(), opt.context)?
        } else {
            trace::read(
                BufReader::new(File::open(path).map_err(|e| e.to_string())?),
                opt.context,
            )?
        };
        let data = window(&log, &opt)?;
        actual = data.iter().map(|o| o.shown.unwrap()).collect();
        opt.frames = actual.len();
        first_real = usize::from(data[0].generated);
        if !opt.csv {
            let lost = log.outputs.iter().filter(|o| o.lost).count();
            let pending = log
                .outputs
                .iter()
                .filter(|o| o.shown.is_none() && !o.lost)
                .count();
            println!("Context {} ({} outputs, {lost} discarded, {pending} missing feedback), selected {} outputs from ordinal {}",log.context,log.outputs.len(),data.len(),data[0].ordinal);
            diagnostics(data, opt.clock.depth);
        }
        if opt.fit > 0 && opt.fit < actual.len() {
            opt.clock.fit(&actual[..=opt.fit])?;
        }
    }
    if opt.frames.saturating_sub(opt.fit) < 8 {
        return Err("need at least eight outputs after training".into());
    }
    let c = opt.clock;
    let models = [
        ("FIFO + timers", Case::Timed),
        ("earlier commit", Case::EarlyCommit),
        ("no correction", Case::NoCorrection),
        ("no timers", Case::NoTimer),
        ("smooth estimate", Case::Smooth),
    ]
    .map(|(name, case)| (name, c.run(case, opt.frames)));
    if opt.csv {
        println!(
            "output,training,observed_us,timed_us,early_us,no_correction_us,untimed_us,smooth_us"
        );
        for i in 1..opt.frames {
            let gap = |v: &[u64]| (v[i] - v[i - 1]) as f64 / 1000.;
            print!("{i},{},", u8::from(i <= opt.fit));
            if !actual.is_empty() {
                print!("{:.3}", gap(&actual));
            }
            for (_, v) in &models {
                print!(",{:.3}", gap(v));
            }
            println!();
        }
        return Ok(());
    }
    println!("Full FIFO model at {} Hz, depth {}, estimate {:.3} to {:.3} ms, {} training intervals excluded",
        c.hz,c.depth,c.initial as f64/MS,c.floor as f64/MS,opt.fit);
    println!("                 realFPS   outFPS  mid95 ms   gap95 ms   short   cycles");
    let show =
        |name, v: &[u64]| report(name, &v[opt.fit..], first_real ^ (opt.fit % 2), c.period());
    if !actual.is_empty() {
        show("observed", &actual);
    }
    for (name, times) in &models {
        show(name, times);
    }
    if !actual.is_empty() {
        pattern::compare(&actual[opt.fit..], &models[0].1[opt.fit..], c.period());
    }
    println!("Cycle = length x repeats. All models assume ready frames, no discards. See --help.");
    Ok(())
}

fn main() -> ExitCode {
    match options().and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("framegen-vulkan: {msg}");
            ExitCode::FAILURE
        }
    }
}
