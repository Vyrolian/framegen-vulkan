//! The optional versioned statistics in a renderer snapshot. Legacy snapshots
//! still work, including those from a game left running during a UI upgrade.
#[derive(Debug, PartialEq)]
pub struct Reading {
    pub label: String,
    pub distribution: Option<Distribution>,
    pub session: String,
    pub recent: String,
    pub detail: &'static str,
    pub extra: [String; 2],
    pub emphasis: bool,
    pub group: bool,
}

#[derive(Debug, PartialEq)]
pub struct Distribution {
    pub section: &'static str,
    /// p95 and p99 for each of the two periods. The main values are medians.
    pub tails: [[String; 2]; 2],
}

impl Reading {
    pub fn export_rows(&self) -> impl Iterator<Item = (String, &str, &str)> {
        let first = self.distribution.as_ref().map_or_else(
            || self.label.clone(),
            |d| format!("{} · {} — median", d.section, self.label),
        );
        let tails = self.distribution.iter().flat_map(move |d| {
            ["p95", "p99"]
                .into_iter()
                .enumerate()
                .map(move |(i, name)| {
                    (
                        format!("{} · {} — {name}", d.section, self.label),
                        d.tails[0][i].as_str(),
                        d.tails[1][i].as_str(),
                    )
                })
        });
        std::iter::once((first, self.session.as_str(), self.recent.as_str())).chain(tails)
    }
}

type Percentiles = Option<[u64; 3]>;

#[derive(Default)]
pub(crate) struct Submission {
    pub unreliable: bool,
    pub midpoint: Percentiles,
    pub multi: Percentiles,
}

#[derive(Default)]
pub(crate) struct Host {
    pub gap: Percentiles,
    pub delay: Percentiles,
    pub display_counts: Option<[u64; 3]>,
}

#[derive(Default)]
pub(crate) struct AntiLag {
    pub counts: Option<[u64; 2]>,
    pub submit: Percentiles,
    pub screen: Percentiles,
}

#[derive(Default)]
pub(crate) struct Pacing {
    pub real_time: Percentiles,
    pub generated_time: Percentiles,
    pub real_gap: Percentiles,
    pub submitted: Percentiles,
    pub displayed: Percentiles,
}

/// What the table shows for one period.
#[derive(Default)]
pub(crate) struct Period {
    pub pacing: Option<Pacing>,
    pub submission: Submission,
    pub host: Host,
    pub anti_lag: AntiLag,
    pub context: u64,
    pub game: Option<f64>,
    pub shown: Option<f64>,
    pub output: Option<f64>,
    pub lost: Option<u64>,
    pub skipped: Option<u64>,
    pub midpoint: Percentiles,
    pub gap: Percentiles,
    pub simulation: Percentiles,
    pub application: Percentiles,
    pub copy: Percentiles,
    pub multi: Percentiles,
}

fn number(field: &str, limit: f64) -> Option<Option<f64>> {
    if field == "-" {
        return Some(None);
    }
    let n = field.parse().ok()?;
    (0.0..=limit).contains(&n).then_some(Some(n))
}

fn triple(field: &str) -> Option<Percentiles> {
    if field == "-" {
        return Some(None);
    }
    let mut fields = field.split(',');
    let mut read = || fields.next()?.parse::<u64>().ok();
    let values = [read()?, read()?, read()?];
    (fields.next().is_none() && values.is_sorted()).then_some(Some(values))
}

pub(super) fn parse(line: &str) -> Option<(usize, Period)> {
    let mut it = line
        .strip_prefix("fgvk-live-stats version=1 ")?
        .split_ascii_whitespace();
    let context = it.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match it.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let mut field = |key: &str| it.next()?.strip_prefix(key);
    let period = Period {
        pacing: None,
        submission: Submission::default(),
        host: Host::default(),
        anti_lag: AntiLag::default(),
        context,
        game: number(field("game=")?, 1e9)?,
        shown: number(field("shown=")?, 1e9)?,
        output: number(field("output=")?, 1e9)?,
        lost: match field("lost=")? {
            "-" => None,
            n => Some(n.parse().ok()?),
        },
        skipped: Some(field("skipped=")?.parse().ok()?),
        midpoint: {
            // Validate legacy percentages, but never infer current flags from them.
            number(field("scanout=")?, 100.0)?;
            number(field("vsync=")?, 100.0)?;
            triple(field("midpoint=")?)?
        },
        gap: triple(field("gap=")?)?,
        simulation: triple(field("simulation=")?)?,
        application: triple(field("application=")?)?,
        copy: triple(field("copy=")?)?,
        multi: triple(field("multi=")?)?,
    };
    it.next().is_none().then_some((index, period))
}

pub(super) fn pacing(line: &str) -> Option<(usize, u64, Pacing)> {
    let mut fields = line
        .strip_prefix("fgvk-live-pacing ")?
        .split_ascii_whitespace();
    let version = fields.next()?;
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let mut read = |key: &str| triple(fields.next()?.strip_prefix(key)?);
    let submitted = read("submitted=")?;
    let displayed = read("displayed=")?;
    // Version 1 recorded only the real interval error, never the individual call error.
    let (real_time, generated_time, real_gap) = match version {
        "version=1" => {
            let gap = read("real_error=")?;
            (None, read("generated_error=")?, gap)
        }
        "version=2" => (
            read("real_time=")?,
            read("generated_time=")?,
            read("real_gap=")?,
        ),
        _ => return None,
    };
    let timing = Pacing {
        submitted,
        displayed,
        real_time,
        generated_time,
        real_gap,
    };
    fields.next().is_none().then_some((index, context, timing))
}

pub(super) fn anti_lag(line: &str) -> Option<(usize, u64, AntiLag)> {
    let mut fields = line
        .strip_prefix("fgvk-live-antilag ")?
        .split_ascii_whitespace();
    let counted = match fields.next()? {
        "version=1" => false,
        "version=2" => true,
        _ => return None,
    };
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let counts = if counted {
        Some([
            fields
                .next()?
                .strip_prefix("submit_count=")?
                .parse::<u64>()
                .ok()?,
            fields
                .next()?
                .strip_prefix("screen_count=")?
                .parse::<u64>()
                .ok()?,
        ])
    } else {
        None
    };
    let submit = triple(fields.next()?.strip_prefix("submit=")?)?;
    let screen = triple(fields.next()?.strip_prefix("screen=")?)?;
    if counts.is_some_and(|[a, b]| (a > 0) != submit.is_some() || (b > 0) != screen.is_some()) {
        return None;
    }
    fields.next().is_none().then_some((
        index,
        context,
        AntiLag {
            submit,
            screen,
            counts,
        },
    ))
}

pub(super) fn host(line: &str) -> Option<(usize, u64, Host)> {
    let mut fields = line
        .strip_prefix("fgvk-live-host version=1 ")?
        .split_ascii_whitespace();
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let mut count = |name: &str| fields.next()?.strip_prefix(name)?.parse::<u64>().ok();
    let display_counts = Some([
        count("mid=")?.saturating_add(count("multi=")?),
        count("gap_count=")?,
        count("latency=")?,
    ]);
    let gap = triple(fields.next()?.strip_prefix("gap=")?)?;
    let delay = triple(fields.next()?.strip_prefix("delay=")?)?;
    fields.next().is_none().then_some((
        index,
        context,
        Host {
            gap,
            delay,
            display_counts,
        },
    ))
}

pub(super) fn submission(line: &str) -> Option<(usize, u64, Submission)> {
    let mut fields = line
        .strip_prefix("fgvk-live-submit version=1 ")?
        .split_ascii_whitespace();
    let context = fields.next()?.strip_prefix("context=")?.parse().ok()?;
    let index = match fields.next()? {
        "session" => 0,
        "recent" => 1,
        _ => return None,
    };
    let unreliable = match fields.next()? {
        "unreliable=1" => true,
        "unreliable=0" => false,
        _ => return None,
    };
    let midpoint = triple(fields.next()?.strip_prefix("midpoint=")?)?;
    let multi = triple(fields.next()?.strip_prefix("multi=")?)?;
    fields.next().is_none().then_some((
        index,
        context,
        Submission {
            unreliable,
            midpoint,
            multi,
        },
    ))
}

fn value<T>(x: Option<T>, fmt: impl FnOnce(T) -> String) -> String {
    x.map_or_else(|| "—".to_owned(), fmt)
}

enum Coverage {
    Submit,
    Screen,
    Display(usize),
    Input(usize),
}

enum Layout {
    First,
    Next,
    Distribution(&'static str),
}

// The order and height are independent of coverage. A missing sample
// changes one cell, including while dragging a saved log selection.
pub(crate) fn table([session, recent]: [Period; 2]) -> Vec<Reading> {
    let periods = [&session, &recent];
    let mut rows = Vec::new();
    let mut add =
        |name: &str, [session, recent]: [String; 2], detail: &'static str, emphasis, group| {
            rows.push(Reading {
                label: name.to_owned(),
                distribution: None,
                session,
                recent,
                detail,
                extra: Default::default(),
                emphasis,
                group,
            });
        };
    let fps = |n| value(n, |n: f64| format!("{n:.2}"));
    add(
        "Game FPS",
        periods.map(|p| fps(p.game)),
        "Application presents per second.",
        true,
        false,
    );
    add(
        "Submitted FPS",
        periods.map(|p| fps(p.output)),
        "Real and generated present calls per second.",
        false,
        false,
    );
    add(
        "Displayed FPS",
        periods.map(|p| fps(p.shown)),
        "Outputs the compositor reported as displayed, including generated frames.",
        true,
        false,
    );
    let micros = |x: u64| format!("{x} µs");
    let millis = |x: u64| format!("{:.2} ms", x as f64 / 1000.);
    let latency = |x: u64| format!("{:.1} ms", x as f64 / 1000.);
    let copy = |x: u64| format!("{:.3} ms", x as f64 / 1000.);
    use Coverage::{Display, Input, Screen, Submit};
    use Layout::{Distribution, First, Next};
    let mut series = |label: &str,
                      data: [Percentiles; 2],
                      format: fn(u64) -> String,
                      detail: &'static str,
                      coverage: Coverage,
                      layout: Layout| {
        let counts = periods.map(|p| match coverage {
            Display(i) => p.host.display_counts.map(|n| n[i]),
            Input(i) => p.anti_lag.counts.map(|n| n[i]),
            Screen | Submit => None,
        });
        let screen = matches!(coverage, Display(_) | Screen | Input(1));
        let sample = |j: usize, i: usize| {
            let minimum = if matches!(coverage, Input(_)) {
                [1, 20, 100][i]
            } else {
                1
            };
            data[j]
                .filter(|_| counts[j].is_none_or(|n| n >= minimum))
                .map(|t| t[i])
        };
        let extra = [0, 1].map(|j| {
            let mut fields = Vec::new();
            if let Some(n) = counts[j] {
                fields.push(if n == 1 {
                    "1 sample".into()
                } else {
                    format!("{n} samples")
                });
            }
            if screen && periods[j].submission.unreliable {
                fields.push("Invalid display times excluded".to_owned());
            }
            for (i, name) in [(1, "p95"), (2, "p99")] {
                if let Some(t) = sample(j, i) {
                    fields.push(format!("{name} {}", format(t)));
                }
            }
            fields.join(" · ")
        });
        let values = |i| [0, 1].map(|j| value(sample(j, i), format));
        let [session, recent] = values(0);
        let distribution = match layout {
            Distribution(section) => Some(self::Distribution {
                section,
                tails: [0, 1].map(|j| [1, 2].map(|i| value(sample(j, i), format))),
            }),
            _ => None,
        };
        rows.push(Reading {
            label: if distribution.is_some() {
                label.into()
            } else {
                format!("{label} — median")
            },
            distribution,
            session,
            recent,
            detail,
            extra,
            emphasis: true,
            group: matches!(layout, First),
        });
    };
    const ACCURACY: &str = "Schedule accuracy";
    const SUBMISSION: &str = "Sent to driver";
    const DISPLAY: &str = "Shown on screen";
    series(
        "Real vs plan",
        periods.map(|p| p.pacing.as_ref().and_then(|v| v.real_time)),
        micros,
        "How early or late FGVK called present for each real frame relative to its planned time.",
        Submit,
        Distribution(ACCURACY),
    );
    series(
        "Generated vs plan",
        periods.map(|p| p.pacing.as_ref().and_then(|v| v.generated_time)),
        micros,
        "How early or late FGVK called present for each generated frame relative to its planned time.",
        Submit, Distribution(ACCURACY),
    );
    series(
        "Real gap vs plan",
        periods.map(|p| p.pacing.as_ref().and_then(|v| v.real_gap)),
        micros,
        "Difference between the planned and actual interval between two real submissions. A constant delay on both calls cancels out.",
        Submit, Distribution(ACCURACY),
    );
    series(
        "Real gap vs previous gap",
        periods.map(|p|p.host.gap), millis,
        "How much the interval between real submissions changed from the previous interval, even if both matched the plan.",
        Submit, Distribution(SUBMISSION),
    );
    // A legacy snapshot can give the right answer for a single group size.
    // Two sets of percentiles cannot be combined without the samples.
    series(
        "Generated vs even spacing",
        periods.map(|p| p.pacing.as_ref().map_or_else(||p.submission.midpoint.xor(p.submission.multi), |v| v.submitted)),
        micros,
        "Distance from even spacing between the surrounding real present calls. A single generated frame should be halfway between them.",
        Submit, Distribution(SUBMISSION),
    );
    series(
        "Real gap vs previous gap",
        periods.map(|p|p.gap), millis,
        "How much the interval between displayed real frames changed from the previous interval, using compositor timestamps.",
        Display(1), Distribution(DISPLAY),
    );
    series(
        "Generated vs even spacing",
        periods.map(|p|p.pacing.as_ref().map_or_else(||p.midpoint.xor(p.multi),|v| v.displayed)),
        micros,
        "Distance from even spacing between the surrounding displayed real frames. Requires reliable compositor timestamps.",
        Display(0), Distribution(DISPLAY),
    );
    series(
        "Game present to driver",
        periods.map(|p| p.host.delay),
        millis,
        "Time from the game entering present to FGVK calling the driver for that real frame. Excludes later driver, compositor and screen time.",
        Submit,
        First,
    );
    series(
        "Game present to screen",
        periods.map(|p| p.application),
        latency,
        "Application vkQueuePresentKHR entry to the display time of the real frame.",
        Display(2),
        Next,
    );
    series(
        "Simulation to screen",
        periods.map(|p| p.simulation),
        latency,
        "Reflex simulation start to the display time of the real frame.",
        Screen,
        Next,
    );
    series(
        "Anti-Lag to driver (est.)",
        periods.map(|p| p.anti_lag.submit),
        latency,
        "End of the Anti-Lag input wait to the real frame’s present call. Includes game rendering. Without frame IDs, one input between game presents gives an estimate.",
        Input(0),
        Next,
    );
    series(
        "Anti-Lag to screen (est.)",
        periods.map(|p| p.anti_lag.screen),
        latency,
        "End of the Anti-Lag input wait to the real frame’s reported display time. Requires reliable display timestamps. Excludes mouse and panel latency.",
        Input(1),
        Next,
    );
    series(
        "Real GPU copy",
        periods.map(|p| p.copy),
        copy,
        "GPU timestamps from the transfer stage to the end of the real frame copy. Excludes CPU time and generated frames.",
        Submit,
        Distribution("GPU cost"),
    );
    for (name, counts, detail, first) in [
        ("Lost frames", periods.map(|p| p.lost), "Outputs explicitly discarded by the compositor. Missing callbacks do not count as losses.",true),
        ("Skipped generation",periods.map(|p|p.skipped),"Planned generated frames skipped by the renderer before presentation.",false)
    ] {
        let [session,recent]=counts.map(|n|value(n,|n|n.to_string()));
        rows.push(Reading {label:name.into(),distribution:None,session,recent,detail,extra:Default::default(),emphasis:first,group:first});
    }
    rows
}
