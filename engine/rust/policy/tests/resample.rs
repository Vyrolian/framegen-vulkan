// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Runs simulated games through the grid and the display clock.
use fgvk_policy::{
    resample::{copy_lead_ns, Batch, Display, Grid, Limits, Ready},
    Time,
};

fn at(ns: u64) -> Time {
    Time::from_ns(ns)
}

#[test]
fn only_untimed_target_outputs_move_the_copy_by_at_most_one_step() {
    assert_eq!(copy_lead_ns(None, true, false), 0);
    for (step_ns, expected) in [
        (0, 0),
        (4_166_667, 4_166_667),
        (5_882_353, 5_882_353),
        (16_666_667, 6_000_000),
        (u64::MAX, 6_000_000),
    ] {
        let batch = Batch {
            step_ns,
            ..Batch::default()
        };
        assert_eq!(copy_lead_ns(Some(&batch), true, false), expected);
        assert_eq!(copy_lead_ns(Some(&batch), false, false), 0);
        assert_eq!(copy_lead_ns(Some(&batch), true, true), 0);
    }
}

const MS: f64 = 1e6;

#[derive(Default)]
struct Run {
    /// Game time and display time of every output, and whether it was real.
    outputs: Vec<(f64, f64, bool)>,
    sources: usize,
    seconds: f64,
}

impl Run {
    fn rate(&self) -> f64 {
        self.outputs.len() as f64 / self.seconds
    }
    fn real(&self) -> f64 {
        self.outputs.iter().filter(|o| o.2).count() as f64 / self.sources as f64
    }
    fn gaps(&self) -> Vec<f64> {
        let mut gaps: Vec<_> = self
            .outputs
            .windows(2)
            .map(|w| (w[1].1 - w[0].1) / MS)
            .collect();
        gaps.sort_by(f64::total_cmp);
        gaps
    }
    fn delays(&self) -> Vec<f64> {
        let mut delays: Vec<_> = self.outputs.iter().map(|o| (o.1 - o.0) / MS).collect();
        delays.sort_by(f64::total_cmp);
        delays
    }
}

fn share(sorted: &[f64], part: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * part) as usize]
}

/// Deterministic noise between minus one and one.
fn noise(seed: &mut u64) -> f64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed % 20001) as f64 / 10000.0 - 1.0
}

/// `period(i)` is the i-th frame time in milliseconds, plus jitter.
fn play(limits: Limits, frames: usize, jitter: f64, period: impl Fn(usize) -> f64) -> Run {
    let (mut grid, mut display) = (Grid::default(), Display::default());
    let (mut run, mut seed) = (Run::default(), 0x9e37_79b9_7f4a_7c15);
    let (mut now, mut worker) = (1e9, 0.0f64);
    let settle = frames / 4;
    let mut start = 0.0;
    for i in 0..frames {
        let previous = now;
        now += (period(i) + jitter * noise(&mut seed)) * MS;
        let batch = grid.source(at(now as u64), &limits);
        assert!(batch.samples.samples().len() <= limits.capacity);
        if i == settle {
            start = now;
        }
        // Generation takes 3 ms. The worker finishes the last batch first.
        let finished = now + 3.0 * MS;
        let ready = finished.max(worker);
        let found = Ready {
            arrival: at(now as u64),
            now: at(ready as u64),
            finished: (finished >= worker).then_some(at(ready as u64)),
        };
        let times = display.times(found, &batch).map(Time::ns);
        let content = batch
            .samples
            .samples()
            .iter()
            .map(|&t| (previous + (now - previous) * f64::from(t), false))
            .chain(batch.real.then_some((now, true)));
        for ((at, real), &shown) in content.zip(&times) {
            assert!(shown as f64 >= ready - 1.0);
            worker = shown as f64;
            if i > settle {
                run.outputs.push((at, shown as f64, real));
            }
        }
        run.sources += usize::from(i > settle);
    }
    run.seconds = (now - start) / 1e9;
    run
}

fn limits(target: f64, multiplier: usize) -> Limits {
    Limits {
        target,
        multiplier,
        capacity: multiplier.min(4),
        whole: false,
        exact: false,
    }
}

#[test]
fn a_full_fifo_does_not_create_its_own_extra_outputs() {
    let limits = Limits {
        whole: true,
        ..limits(170.0, 2)
    };
    for hz in [168, 169, 170] {
        let mut grid = Grid::default();
        let mut admitted = at(1_000_000_000);
        let mut entered = admitted - 3_000_000;
        assert!(
            grid.present(entered, admitted.since(entered), &limits)
                .restart
        );
        // A full queue releases the next set when this batch has left.
        // CPU time varies by +/-2 ms. The next frame starts after admission.
        let mut queued = 2;
        for i in 0..512 {
            let next = admitted + if i % 2 == 0 { 10_000_000 } else { 6_000_000 };
            admitted = next.max(admitted + queued * (1_000_000_000 / hz));
            let wait = admitted.since(next).min(1_000_000_000 / hz);
            let batch = grid.present(next, wait, &limits);
            assert_eq!(batch.span_ns, next.since(entered));
            assert_eq!(grid.beat(), Some(next));
            assert_eq!(batch.outputs(), 2, "{hz} Hz, source {i}");
            queued = batch.outputs() as u64;
            entered = next;
        }
        // A slow frame after the wait still gets an extra output. A pause
        // still restarts the grid.
        let slow = admitted + 19_000_000;
        assert_eq!(grid.present(slow, 0, &limits).outputs(), 3);
        let resumed = slow + 400_000_000;
        assert!(grid.present(resumed, 0, &limits).restart);
    }
}

#[test]
fn admission_does_not_move_exact_or_even_grid_outputs() {
    for exact in [false, true] {
        let limits = Limits {
            exact,
            whole: exact,
            ..limits(170.0, 4)
        };
        let (mut reference, mut blocked) = (Grid::default(), Grid::default());
        for i in 0..128 {
            let start = at(1_000_000_000 + i * 11_764_706 + i % 3 * 1_000_000);
            let wait = i % 2 * 5_000_000;
            assert_eq!(
                blocked.present(start, wait, &limits),
                reference.source(start, &limits)
            );
            assert_eq!(blocked.beat(), reference.beat());
        }
    }
}

#[test]
fn any_source_rate_reaches_the_target_evenly() {
    for target in [90.0, 120.0, 144.0, 165.0, 240.0] {
        for fps in [48.0, 60.0, 71.0, 83.0, 97.0, 110.0] {
            if fps * 4.0 < target || fps > target {
                continue;
            }
            let run = play(limits(target, 4), 4000, 0.0, |_| 1000.0 / fps);
            let step = 1000.0 / target;
            let name = format!("{fps} to {target}");
            assert!(
                (run.rate() / target - 1.0).abs() < 0.01,
                "{name}: {}",
                run.rate()
            );
            let gaps = run.gaps();
            assert!(gaps[0] > step * 0.95, "{name}: {}", gaps[0]);
            assert!(share(&gaps, 0.999) < step * 1.05, "{name}: {gaps:?}");
            // Motion advances with the display.
            let delays = run.delays();
            let spread = delays.last().unwrap() - delays[0];
            assert!(spread < step * 0.3, "{name}: {spread}");
        }
    }
}

#[test]
fn whole_ratios_show_every_real_frame() {
    for (fps, target, multiplier) in [
        (60.0, 120.0, 4),
        (60.1, 120.0, 4),
        (59.8, 120.0, 4),
        (48.0, 144.0, 3),
        (120.0, 120.0, 2),
        // Beyond the limit, spread what the limit allows.
        (30.0, 240.0, 3),
        (50.0, 240.0, 2),
    ] {
        let run = play(limits(target, multiplier), 3000, 0.1, |_| 1000.0 / fps);
        let name = format!("{fps} to {target}");
        assert!(run.real() > 0.995, "{name}: {}", run.real());
        let expected = (target / fps).round().min(multiplier as f64);
        let ratio = run.outputs.len() as f64 / run.sources as f64;
        assert!((ratio - expected).abs() < 0.01, "{name}: {ratio}");
    }
}

#[test]
fn uneven_frame_times_keep_the_rate_and_the_motion() {
    for (fps, jitter) in [(75.0, 1.5), (60.0, 3.0), (45.0, 4.0)] {
        let run = play(limits(120.0, 4), 4000, jitter, |_| 1000.0 / fps);
        let name = format!("{fps} ± {jitter} ms");
        assert!(
            (run.rate() / 120.0 - 1.0).abs() < 0.02,
            "{name}: {}",
            run.rate()
        );
        let gaps = run.gaps();
        assert!(gaps[0] > 7.9, "{name}: {}", gaps[0]);
        assert!(share(&gaps, 0.97) < 9.0, "{name}: {}", share(&gaps, 0.97));
        // The delay covers one source interval, generation and the jitter.
        let delay = share(&run.delays(), 0.5);
        let bound = 1000.0 / fps + 3.0 + jitter + 2.0;
        println!(
            "{name}: rate {:.1} real {:.2} delay p1 {:.1} p50 {delay:.1} p99 {:.1}",
            run.rate(),
            run.real(),
            share(&run.delays(), 0.01),
            share(&run.delays(), 0.99)
        );
        assert!(delay < bound, "{name}: {delay} over {bound}");
    }
}

#[test]
fn a_changing_rate_is_followed_and_never_exceeds_the_target() {
    let swing = |i: usize| 14.0 + 6.0 * (i as f64 / 90.0).sin();
    let run = play(limits(144.0, 4), 6000, 0.3, swing);
    assert!((run.rate() / 144.0 - 1.0).abs() < 0.02, "{}", run.rate());
    assert!(share(&run.gaps(), 0.99) < 1000.0 / 144.0 * 1.25);
}

#[test]
fn bursts_do_not_look_like_pauses() {
    for frames in [[4.0, 17.0, 9.0], [2.0, 24.0, 2.0]] {
        let run = play(limits(120.0, 4), 4000, 0.5, |i| frames[i % 3]);
        assert!((run.rate() / 120.0 - 1.0).abs() < 0.02, "{}", run.rate());
        assert!(share(&run.gaps(), 0.99) < 9.0);
    }
}

#[test]
fn a_hitch_costs_its_own_gap_only() {
    let hitch = |i: usize| if i % 200 == 199 { 90.0 } else { 1000.0 / 70.0 };
    let run = play(limits(120.0, 4), 3000, 0.2, hitch);
    let delays = run.delays();
    assert!(*delays.last().unwrap() < 30.0, "{:?}", delays.last());
    let long = run.gaps().iter().filter(|&&gap| gap > 60.0).count();
    let hitches = run.sources / 200;
    assert!(
        (hitches - 1..=hitches + 1).contains(&long),
        "{long} of {hitches}"
    );
}

#[test]
fn a_source_above_the_target_drops_frames_instead_of_queueing() {
    let run = play(limits(60.0, 2), 4000, 0.2, |_| 1000.0 / 97.0);
    assert!((run.rate() - 60.0).abs() < 1.0, "{}", run.rate());
    assert!(*run.delays().last().unwrap() < 40.0);
}

#[test]
fn refused_generation_and_new_targets_start_from_the_real_frame() {
    let mut grid = Grid::default();
    let first = grid.source(at(1_000_000_000), &limits(120.0, 4));
    assert!(first.restart && first.real && first.outputs() == 1);
    let next = grid.source(at(1_011_000_000), &limits(120.0, 4));
    assert_eq!((next.samples.samples().len(), next.real), (1, false));
    grid.shown();
    let after = grid.source(at(1_022_000_000), &limits(120.0, 4));
    assert_eq!(after.samples.samples().len(), 1);
    assert!((after.samples.samples()[0] - 8.333 / 11.0).abs() < 1e-3);
    let other = grid.source(at(1_033_000_000), &limits(144.0, 4));
    assert_eq!(
        other,
        Batch {
            restart: true,
            real: true,
            ..other
        }
    );
}

#[test]
fn blocked_output_moves_later_slots() {
    let mut display = Display::default();
    let batch = Batch {
        real: true,
        step_ns: 8_000_000,
        span_ns: 8_000_000,
        ..Batch::default()
    };
    let mut first = |now| {
        let found = Ready {
            arrival: at(now),
            now: at(now),
            finished: Some(at(now)),
        };
        display.times(found, &batch)[0].ns()
    };
    assert_eq!(first(100), 100);
    assert_eq!(first(200), 8_000_100);
    display.sent(at(20_000_000), 8_000_000);
    let found = Ready {
        arrival: at(300),
        now: at(300),
        finished: Some(at(300)),
    };
    assert_eq!(display.times(found, &batch)[0], at(28_000_000));
}

#[test]
fn a_whole_source_shows_every_real_frame_on_an_even_grid() {
    // 72 FPS behind a cap at 144, with up to 2 ms of jitter.
    let mut grid = Grid::default();
    let mut display = Display::default();
    let limits = Limits {
        whole: true,
        ..limits(144.0, 2)
    };
    let (mut last, mut worst) = (0u64, 0u64);
    for i in 0..2000u64 {
        let now = 1_000_000_000 + i * 13_888_889 + (i * 7919 % 2_000) * 1_000;
        let batch = grid.source(at(now), &limits);
        assert!(batch.real, "source {i}");
        if i > 0 {
            assert_eq!(batch.outputs(), 2, "source {i}");
        }
        let ready = Ready {
            arrival: at(now),
            now: at(now + 4_000_000),
            finished: Some(at(now + 4_000_000)),
        };
        let times = display.times(ready, &batch).map(Time::ns);
        for &at in &times[..batch.outputs()] {
            if i > 200 {
                worst = worst.max((at - last).abs_diff(6_944_444));
            }
            last = at;
        }
    }
    assert!(worst < 400_000, "{worst}");
}

#[test]
fn a_whole_source_below_its_cap_still_reaches_the_target() {
    for (fps, target, multiplier) in [
        (71.0, 150.0, 2),
        (63.0, 150.0, 2),
        (54.0, 150.0, 2),
        (74.0, 240.0, 3),
        (50.0, 240.0, 4),
    ] {
        let limits = Limits {
            whole: true,
            capacity: 4,
            ..limits(target, multiplier)
        };
        // Two milliseconds of jitter around the usual interval.
        let interval = |i: usize| 1000.0 / fps + (i * 7919 % 200) as f64 / 100.0 - 1.0;
        let run = play(limits, 4000, 0.0, interval);
        let name = format!("{fps} to {target}");
        assert!((run.rate() / target - 1.0).abs() < 0.01, "{name}");
        let real = run.outputs.iter().filter(|o| o.2).count();
        assert_eq!(real, run.sources, "{name}");
        let (gaps, step) = (run.gaps(), 1000.0 / target);
        assert!(gaps[0] > step * 0.85, "{name}: {}", gaps[0]);
        assert!(
            share(&gaps, 0.995) < step * 1.15,
            "{name}: {}",
            share(&gaps, 0.995)
        );
        // Motion strays from the display by at most about half a step each way.
        let delays = run.delays();
        let spread = share(&delays, 0.99) - share(&delays, 0.01);
        assert!(spread < step * 1.6, "{name}: {spread} of {step}");
    }
}

/// Positions of the real frames against an even display, in units of
/// `STEP / 40`, for sources `gaps` apart. None when a gap has no output.
fn errors(gaps: &[u64]) -> Option<Vec<i64>> {
    const STEP: u64 = 10_000_000;
    let limits = Limits {
        whole: true,
        capacity: 4,
        ..limits(100.0, 2)
    };
    let mut grid = Grid::default();
    let mut now = 1_000_000_000;
    assert!(grid.source(at(now), &limits).real);
    let mut error = 0;
    let mut errors = vec![0];
    for gap in gaps {
        now += gap * STEP / 40;
        let batch = grid.source(at(now), &limits);
        if !batch.real || batch.restart || batch.step_ns != STEP {
            return None;
        }
        error += batch.outputs() as i64 * 40 - *gap as i64;
        errors.push(error);
    }
    Some(errors)
}

/// Whether a source looks held by its cap, where the step follows it instead.
fn held(gaps: &[u64]) -> bool {
    (1..=gaps.len()).any(|n| {
        let sum: u64 = gaps[..n].iter().sum();
        sum.abs_diff(80 * n as u64) * 100 <= 80 * n as u64
    })
}

/// Every order of six intervals from one to three steps: all real frames are
/// shown, no step stays empty, and motion is never off by more than half a
/// step.
#[test]
fn every_short_sequence_stays_within_half_a_step() {
    const GAPS: [u64; 9] = [40, 47, 55, 63, 71, 86, 97, 109, 120];
    let mut checked = 0;
    for code in 0..9usize.pow(6) {
        let gaps: [u64; 6] = std::array::from_fn(|i| GAPS[code / 9usize.pow(i as u32) % 9]);
        if held(&gaps) {
            continue;
        }
        let errors = errors(&gaps).unwrap_or_else(|| panic!("{gaps:?}"));
        assert!(errors.iter().all(|e| e.abs() <= 20), "{gaps:?}: {errors:?}");
        checked += 1;
    }
    assert!(checked > 300_000, "{checked}");
}

/// A source that meets `q` evenly spread phases of a step needs a spread of at
/// least `(q - 1) / q` steps, whichever step each real frame takes.
#[test]
fn no_assignment_of_all_real_frames_has_less_motion_error() {
    for (gap, phases) in [
        (90, 4),
        (100, 2),
        (88, 5),
        (85, 8),
        (92, 10),
        (84, 10),
        (110, 4),
    ] {
        let errors = errors(&vec![gap; 60]).unwrap();
        let spread = errors.iter().max().unwrap() - errors.iter().min().unwrap();
        assert_eq!(spread, 40 * (phases - 1) / phases, "{gap}: {errors:?}");
    }
}

/// The first output can lie ahead of the earliest one, after a step that was
/// longer. That leaves more time to spare, not none.
#[test]
fn a_shorter_step_does_not_hide_spare_time() {
    let delay = |early_ns| {
        let batch = Batch {
            real: true,
            step_ns: 8_000_000,
            span_ns: 8_000_000,
            early_ns,
            ..Batch::default()
        };
        let mut display = Display::default();
        let mut last = 0;
        for i in 0..64 {
            let arrival = 1_000_000_000 + i * 8_000_000;
            // The first batch takes longer and leaves its delay behind.
            let now = at(arrival + if i == 0 { 6_000_000 } else { 1_000_000 });
            let ready = Ready {
                arrival: at(arrival),
                now,
                finished: Some(now),
            };
            last = display.times(ready, &batch)[0].since(at(arrival));
        }
        last
    };
    assert!(delay(0) < 3_000_000, "{}", delay(0));
    assert_eq!(delay(-1_000_000), 1_000_000);
}

/// Outputs with a display time leave early, so the worker plans the next batch
/// while the last slot still lies ahead. A stall leaves more delay there than
/// one step can take back.
#[test]
fn a_long_stall_never_puts_an_output_before_the_last_one() {
    const STEP: u64 = 4_166_667;
    let batch = Batch {
        real: true,
        step_ns: STEP,
        span_ns: STEP,
        ..Batch::default()
    };
    let mut display = Display::default();
    let (mut last, mut first, mut delay) = (None, 0, 0);
    for i in 0..400 {
        let arrival = 1_000_000_000 + i * STEP;
        // The first batch is finished 100 ms late.
        let now = at(arrival + if i == 0 { 100_000_000 } else { 1_000_000 });
        let ready = Ready {
            arrival: at(arrival),
            now,
            finished: Some(now),
        };
        let time = display.times(ready, &batch)[0];
        assert!(time >= now && last.is_none_or(|last| time >= last), "{i}");
        last = Some(time);
        delay = time.since(at(arrival));
        first = first.max(delay);
    }
    assert!(first >= 100_000_000 && delay < 3 * STEP, "{first} {delay}");
}
