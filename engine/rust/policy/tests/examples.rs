// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Writes the worked examples of the specification with the real code, so
//! that the two cannot disagree. FGVK_WRITE_EXAMPLES=1 stores a new file.
use fgvk_policy::{
    beat::{Beat, Pace},
    latency::Release,
    lowest::Lowest,
    pacing::Pacer,
    refresh::{AutoCap, Output},
    resample::{Grid, Limits},
    source::{RateChange, SourceClock},
    steady::Steady,
    vblank::{self, Refreshes},
    Ordered, Plan, Time,
};
use std::fmt::Write;

const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/spec/examples.md");
const MS: u64 = 1_000_000;

struct Page(String);

impl Page {
    fn text(&mut self, text: &str) {
        self.0.push_str(text);
        self.0.push('\n');
    }

    fn part(&mut self, title: &str, text: &str, columns: &[&str]) {
        self.text(&format!("\n## {title}\n\n{text}\n"));
        self.row(columns);
        self.row(&vec!["---"; columns.len()]);
    }

    fn row<T: AsRef<str>>(&mut self, cells: &[T]) {
        for cell in cells {
            write!(self.0, "| {} ", cell.as_ref()).unwrap();
        }
        self.text("|");
    }
}

fn number(n: impl ToString) -> String {
    let n = n.to_string();
    let digits = n.trim_start_matches('-');
    let mut out = String::from(&n[..n.len() - digits.len()]);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

fn list(values: impl IntoIterator<Item = String>) -> String {
    let values: Vec<_> = values.into_iter().collect();
    if values.is_empty() {
        "none".into()
    } else {
        values.join(", ")
    }
}

fn samples(plan: &Plan) -> String {
    list(plan.samples().iter().map(|s| format!("{s:.6}")))
}

fn source_cap(page: &mut Page) {
    page.part(
        "Source cap",
        "One clock, in order. The rate changes twice, once with and once without its phase. See [the rule](rate.md#source-cap).",
        &["Now", "Cap", "Change", "Returns at", "Late"],
    );
    let mut clock = SourceClock::default();
    for (now, hz, change) in [
        (1_000 * MS, 60.0, RateChange::Restart),
        (1_005 * MS, 60.0, RateChange::Restart),
        (1_040 * MS, 60.0, RateChange::Restart),
        (1_045 * MS, 59.0, RateChange::PreservePhase),
        (1_075 * MS, 120.0, RateChange::Restart),
        (1_076 * MS, 0.0, RateChange::Restart),
    ] {
        let deadline = clock.schedule(now, hz, change);
        page.row(&[
            number(now),
            hz.to_string(),
            format!("{change:?}"),
            number(deadline.return_ns),
            number(deadline.late_ns),
        ]);
    }
}

fn effective_cap(page: &mut Page) {
    page.part(
        "Effective cap",
        "Each row is a new `AutoCap` with active generation. See [the rule](rate.md#the-effective-cap).",
        &["User cap", "Refresh", "Outputs per source", "Target", "Cap", "Automatic"],
    );
    for (user, refresh, per_source, target) in [
        (0, Some(239.96), 2, None),
        (90, Some(239.96), 2, None),
        (144, Some(239.96), 2, None),
        (0, Some(143.9), 2, Some(180.0)),
        (0, Some(239.96), 2, Some(180.0)),
        (0, Some(239.96), 1, None),
        (0, None, 3, None),
        (0, None, 3, Some(120.0)),
    ] {
        let output = Output { per_source, target };
        let cap = AutoCap::default().step(user, output, true, || refresh);
        let shown = |hz: Option<f64>| hz.map_or("unknown".into(), |hz| hz.to_string());
        page.row(&[
            user.to_string(),
            shown(refresh),
            per_source.to_string(),
            target.map_or("none".into(), |hz| hz.to_string()),
            format!("{:.4}", cap.fps),
            if cap.automatic { "yes" } else { "no" }.into(),
        ]);
    }
}

fn lowest(page: &mut Page) {
    page.part(
        "Lowest multiplier for a target",
        "A target of 180. The game takes the same time for every frame, first 16 ms, from frame 200 on 10 ms. The table has a row for each change. See [the rule](rate.md#lowest-multiplier-for-a-target).",
        &["Frame", "Time", "Multiplier"],
    );
    let (mut lowest, mut now, mut last) = (Lowest::default(), MS, 0);
    for frame in 0..2_500 {
        now += if frame < 200 { 16 * MS } else { 10 * MS };
        let m = lowest.source(Time::from_ns(now), 180.0);
        if m != last {
            page.row(&[frame.to_string(), number(now), m.to_string()]);
            last = m;
        }
    }
}

fn grid(page: &mut Page, title: &str, text: &str, limits: Limits, intervals: &[u64]) {
    let columns = ["Interval", "Samples", "Real", "Step", "Early", "Restart"];
    page.part(title, text, &columns);
    let (mut grid, mut now) = (Grid::default(), 0);
    for &interval in intervals {
        now += interval;
        let batch = grid.source(Time::from_ns(now), &limits);
        let yes = |b: bool| if b { "yes" } else { "no" }.to_string();
        page.row(&[
            number(interval),
            samples(&batch.samples),
            yes(batch.real),
            number(batch.step_ns),
            number(batch.early_ns),
            yes(batch.restart),
        ]);
    }
}

fn grids(page: &mut Page) {
    let limits = Limits {
        target: 200.0,
        multiplier: 2,
        capacity: 4,
        whole: true,
        exact: false,
    };
    grid(
        page,
        "Whole multiples",
        "A target of 200, a multiplier of 2 and room for 4 generated outputs. The first row is the first source. See [the rule](rate.md#whole-multiples).",
        limits,
        &[
            MS, 10 * MS, 10 * MS, 13 * MS, 13 * MS, 13 * MS, 10 * MS, 7 * MS, 300 * MS, 10 * MS,
        ],
    );
    let limits = Limits {
        target: 200.0,
        multiplier: 5,
        capacity: 4,
        whole: true,
        exact: true,
    };
    grid(
        page,
        "Even grid with exact times",
        "A target of 200 for a game whose frames start on the beat or beside it. See [the rule](rate.md#even-grid).",
        limits,
        &[
            MS, 10 * MS, 10 * MS, 15 * MS, 10 * MS, 12 * MS, 13 * MS, 10 * MS, 5 * MS, 40 * MS,
        ],
    );
}

fn beat(page: &mut Page) {
    page.part(
        "The beat",
        "Beats every 5 ms from an origin of 1 002 ms, frames at least two beats apart. See [the rule](rate.md#the-beat).",
        &["Now", "Start"],
    );
    let mut beat = Beat::default();
    beat.follow(Pace {
        origin: Time::from_ns(1_002 * MS),
        step_ns: 5 * MS,
        least: 2,
    });
    for now in [
        1_100 * MS,
        1_103 * MS,
        1_112_200_000,
        1_125 * MS,
        1_500 * MS,
    ] {
        let start = beat.start(Time::from_ns(now)).ns();
        page.row(&[number(now), number(start)]);
    }
}

fn output_times(page: &mut Page) {
    page.part(
        "Output times of a fixed multiplier",
        "A multiplier of 2 and a cap of 100. Every batch is finished 1 ms after its present. These are the times before the [slots](output.md#slots). See [the rule](rate.md#output-times-of-a-fixed-multiplier).",
        &["Arrival", "Deadline", "Method", "Usual gap", "Output times"],
    );
    let (mut pacer, mut steady) = (Pacer::default(), Steady::default());
    let mut arrivals: Vec<u64> = (0..4).map(|i| 1_000 * MS + i * 8 * MS).collect();
    arrivals.extend((1..=9).map(|i| 1_040 * MS + i * 12 * MS));
    for now in arrivals {
        let deadline = pacer.cap(now, 100.0, RateChange::Restart);
        let ready = now + MS;
        steady.finished(Time::from_ns(ready));
        let inside = deadline.late_ns == 0 && now < deadline.return_ns;
        let capped = inside
            .then(|| pacer.capped(ready, deadline.return_ns, 200.0, 2))
            .flatten();
        let method = if capped.is_some() {
            "inside the cap"
        } else {
            "spread"
        };
        let times = capped.map_or_else(
            || {
                pacer.reset_outputs();
                let step = steady.step(10 * MS, 2).unwrap();
                vec![ready, ready + step]
            },
            |batch| batch.targets().collect(),
        );
        page.row(&[
            number(now),
            number(deadline.return_ns),
            method.into(),
            steady.usual().map_or("unknown".into(), number),
            list(times.into_iter().map(number)),
        ]);
    }
}

fn refreshes(page: &mut Page) {
    page.part(
        "Display times",
        "A display with 4 ms between refreshes, one of them at 1 000 ms, and two outputs per source that is usually 16 ms long. See [the rule](output.md#planning-a-batch).",
        &["Real output due", "Refreshes", "Display times"],
    );
    let grid = vblank::Grid::new(1_000 * MS, 4 * MS).unwrap();
    let mut plan = Refreshes::default();
    for due in [1_021 * MS, 1_036 * MS, 1_055 * MS, 1_064 * MS, 1_095 * MS] {
        let shown = plan.assign(grid, due, 16 * MS, 2, None);
        page.row(&[
            number(due),
            list((0..2).map(|i| number(shown.at_ns(i)))),
            list((0..2).map(|i| number(shown.from_ns(i)))),
        ]);
    }
}

fn release(page: &mut Page) {
    page.part(
        "Release controller",
        "An interval of 10 ms. The lead is the time from the arrival to the deadline. See [the rule](waits.md#release-controller).",
        &["Lead", "Delay", "Margin"],
    );
    let mut release = Release::default();
    let ms = MS as i64;
    for lead in [9 * ms, 9 * ms, 8 * ms, 5 * ms, 3 * ms, ms, -60 * ms, 2 * ms] {
        let delay = release.update(true, lead, 10 * ms);
        page.row(&[number(lead), number(delay), number(release.margin())]);
    }
}

fn recovery(page: &mut Page) {
    page.part(
        "Recovery",
        "Every source asks for two generated outputs. The first one is refused, and so is the first probe that has an output. See [the rule](lifetime.md#recovery).",
        &["Now", "Samples", "Result"],
    );
    let (mut ordered, mut outputs) = (Ordered::default(), 0);
    let wanted = Plan::fixed(2).unwrap();
    for now in [0, 100, 250, 260, 270, 280, 500, 780, 790, 800, 810, 820] {
        let at = now * MS;
        let plan = ordered.streaming_plan(at, wanted);
        let result = match &plan {
            None => "not called",
            Some(plan) if plan.samples().is_empty() => {
                ordered.history_submitted();
                "history"
            }
            Some(_) if outputs < 2 => {
                outputs += 1;
                ordered.transport_failed(at);
                "refused"
            }
            Some(_) => {
                ordered.transport_succeeded();
                "delivered"
            }
        };
        let shown = plan.as_ref().map_or("none".into(), samples);
        page.row(&[number(at), shown, result.into()]);
    }
}

#[test]
fn the_specification_shows_what_the_code_does() {
    let mut page = Page(String::new());
    page.text("# Worked examples\n");
    page.text("These tables come from the renderer's own code. The test `policy/tests/examples.rs` calculates them again and fails if they differ, so they can be used to check another implementation. All times are nanoseconds.");
    source_cap(&mut page);
    effective_cap(&mut page);
    lowest(&mut page);
    grids(&mut page);
    beat(&mut page);
    output_times(&mut page);
    refreshes(&mut page);
    release(&mut page);
    recovery(&mut page);
    if std::env::var_os("FGVK_WRITE_EXAMPLES").is_some() {
        std::fs::write(FILE, &page.0).unwrap();
    }
    let stored = std::fs::read_to_string(FILE).unwrap();
    assert!(stored == page.0, "write the examples again, see above");
}
